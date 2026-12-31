use std::sync::Arc;

use super::{ClientEvent, Pending, Runner, constructor_id};
use crate::crypto::mtproto;
use crate::errors::Result;
use crate::raw::core::msg_container;
use crate::raw::{Identifiable, Serializable, functions, types};

// The spec allows 1024 messages per container; these limits stay below it. A body over the size cap
// goes alone, so big uploads don't hold up small requests.
// https://core.telegram.org/mtproto/service_messages#containers
pub(super) const MAX_CONTAINER_MSGS: usize = 1000;
pub(super) const MAX_CONTAINER_BYTES: usize = 1 << 15;
pub(super) const MAX_IDS: usize = 8192;
// msg_id, seqno and length in front of each message in a container.
const HEADER: usize = 16;
const GET_FILE: u32 = <functions::upload::GetFile as Identifiable>::CONSTRUCTOR_ID;
const TAKEOUT: u32 = <functions::InvokeWithTakeout<functions::Ping> as Identifiable>::CONSTRUCTOR_ID;

// Two upload.getFile in one container draw FLOOD_WAITs, so each goes in a container of its own.
fn is_get_file(body: &[u8]) -> bool {
    match constructor_id(body) {
        Some(GET_FILE) => true,
        // Inside a takeout session: the constructor and the takeout id come first.
        Some(TAKEOUT) => constructor_id(body.get(12..).unwrap_or_default()) == Some(GET_FILE),
        _ => false,
    }
}

fn put_header(buf: &mut Vec<u8>, msg_id: i64, seq_no: i32, len: usize) {
    buf.extend_from_slice(&msg_id.to_le_bytes());
    buf.extend_from_slice(&seq_no.to_le_bytes());
    buf.extend_from_slice(&(len as u32).to_le_bytes());
}

impl Runner {
    pub(super) async fn flush(&mut self) -> Result<()> {
        if self.bind_packet() {
            self.write_packet().await?;
        }
        while self.pack() {
            self.write_packet().await?;
        }
        Ok(())
    }

    /// Writes the packet just sealed, which carries msg_ids newer than any before it and none newer than the last
    /// handed out, so a server message referring to one of them places it.
    pub(super) async fn write_packet(&mut self) -> Result<()> {
        self.writer.finish().await?;
        self.writer.sent(self.msg_ids.last());
        Ok(())
    }

    fn begin(&mut self) -> usize {
        self.writer.begin();
        let at = self.writer.buf.len();
        self.writer.buf.resize(at + mtproto::HEADER, 0);
        at
    }

    pub(super) fn seal(&mut self, msg_id: i64, seq_no: i32, body: &[u8]) {
        let at = self.begin();
        self.writer.buf.extend_from_slice(body);
        self.seal_at(at, msg_id, seq_no);
    }

    fn seal_at(&mut self, at: usize, msg_id: i64, seq_no: i32) {
        let salt = self.salt();
        let buf = &mut self.writer.buf;
        if let Some(r) = &self.options.record {
            let body = &buf[at + mtproto::HEADER..];
            let written = if constructor_id(body) == Some(msg_container::ID) {
                let messages = msg_container::parse(body).unwrap_or_default();
                messages.iter().try_for_each(|m| r.record(true, m.msg_id, m.body))
            } else {
                r.record(true, msg_id, body)
            };
            if let Err(error) = written {
                self.events.emit(ClientEvent::RecordingFailed { error: Arc::new(error) });
            }
        }
        mtproto::header(&mut buf[at..], salt, &self.session_id, msg_id, seq_no);
        mtproto::seal(buf, at, &self.auth_key, &self.auth_key_id);
    }

    /// How many service messages and how many requests the next packet has room for, after `acks` bytes of acks.
    fn room(&self, acks: usize) -> (usize, usize) {
        let (mut packed, mut size) = if acks > 0 { (1, HEADER + acks) } else { (0, 0) };
        let mut fits = |body: &[u8]| {
            size += HEADER + body.len();
            packed += 1;
            packed == 1 || (packed <= MAX_CONTAINER_MSGS && size <= MAX_CONTAINER_BYTES)
        };
        let service = self.service.iter().take_while(|(body, _)| fits(body)).count();
        // No API request goes out under a temp key that isn't bound yet or is being replaced: the bind goes
        // alone, service messages (acks, pings, state requests) carry no API call.
        if service < self.service.len() || self.queue.is_empty() || self.temp_key_stale() {
            return (service, 0);
        }
        let mut get_file = false;
        let requests = self.queue.iter().take_while(|p| {
            let second = is_get_file(&p.body) && std::mem::replace(&mut get_file, true);
            !second && fits(&p.body)
        });
        (service, requests.count())
    }

    // Requests move to `pending` before the write, so a failed write re-sends them after the reconnect.
    fn pack(&mut self) -> bool {
        // One whose caller gave up while it waited out a reconnect never goes: the caller may have sent it anew.
        self.drop_unsent();
        let mut acks = Vec::new();
        if !self.acks.is_empty() {
            let n = self.acks.len().min(MAX_IDS);
            types::MsgsAck { msg_ids: self.acks.drain(..n).collect() }.serialize(&mut acks);
        }
        let (service, requests) = self.room(acks.len());
        let acks = (!acks.is_empty()).then_some((acks, false));
        let count = acks.iter().len() + service + requests;
        if count == 0 {
            return false;
        }

        if requests > 0 {
            self.asked.get_or_insert_with(tokio::time::Instant::now);
        }
        // A message alone is the packet's own; more go in a container, whose msg_id must be above theirs.
        let contained = count > 1;
        let mut msg_id = self.msg_ids.next_n(count + usize::from(contained));
        let outer = if contained { msg_id + 4 * count as i64 } else { msg_id };
        let mut seq_no = 0;
        let at = self.begin();
        let mut buf = std::mem::take(&mut self.writer.buf);
        // Once for a file part and what is added around it: growing step by step would copy the part again.
        let bodies: usize = self.queue.iter().take(requests).map(|p| p.body.len()).sum();
        buf.reserve(bodies + 1024);
        if contained {
            buf.extend_from_slice(&msg_container::ID.to_le_bytes());
            buf.extend_from_slice(&(count as u32).to_le_bytes());
        }
        let mut put = |body: &[u8], seq: i32| {
            if contained {
                put_header(&mut buf, msg_id, seq, body.len());
            }
            buf.extend_from_slice(body);
            seq_no = seq;
            msg_id += 4;
            msg_id - 4
        };
        for (body, content_related) in acks.into_iter().chain(self.service.drain(..service)) {
            put(&body, self.seq.next(content_related));
        }
        for p in self.queue.drain(..requests) {
            let msg_id = put(&p.body, self.seq.next(true));
            self.pending.insert(msg_id, Pending { container: outer, acked: false, ..p });
        }
        self.writer.buf = buf;
        if contained {
            seq_no = self.seq.next(false);
        }
        self.seal_at(at, outer, seq_no);
        true
    }
}
