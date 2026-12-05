//! A loopback MTProto DC for the session tests.
//!
//! A server of its own (`serve` and `Conn` below) that reuses the bench harness's mock DC for its constants, users,
//! chats and config, and its `seal`: real transport framing, MTProto 2.0 encryption, containers and acks, over a
//! fixed auth key carried in the session string, so no key exchange is needed. It runs on its own thread and
//! runtime, so a test can pause its own clock without touching the server.
//!
//! `Shared` also makes it a server with the faults the session has to survive: a dropped link, an answer the client
//! never got, a transport error 404, and more updates than the client's queue takes.

#![allow(dead_code)]

#[path = "../../benches/support/mockdc.rs"]
mod mockdc;

#[path = "../../benches/support/seal.rs"]
#[allow(clippy::duplicate_mod)] // the bench harness loads the same file; each module uses its own copy
mod seal;

use std::net::SocketAddr;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use sha1::Sha1;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use vaegram::raw::core::msg_container;
use vaegram::raw::{Deserializable, Identifiable, Serializable, base, functions, types};
use vaegram::storage::{SessionData, session_string};
use vaegram::{Client, ClientBuilder};

const AUTH_KEY: [u8; 256] = mockdc::AUTH_KEY;

const RPC_RESULT: u32 = 0xf35c6d01;
const MSGS_ACK: u32 = <types::MsgsAck as Identifiable>::CONSTRUCTOR_ID;
const MSGS_STATE_REQ: u32 = <types::MsgsStateReq as Identifiable>::CONSTRUCTOR_ID;
const PING: u32 = <functions::Ping as Identifiable>::CONSTRUCTOR_ID;
const PING_DELAY_DISCONNECT: u32 = <functions::PingDelayDisconnect as Identifiable>::CONSTRUCTOR_ID;
const INVOKE_WITH_LAYER: u32 = <functions::InvokeWithLayer<()> as Identifiable>::CONSTRUCTOR_ID;
const INIT_CONNECTION: u32 = <functions::InitConnection<()> as Identifiable>::CONSTRUCTOR_ID;
const GET_CONFIG: u32 = <functions::help::GetConfig as Identifiable>::CONSTRUCTOR_ID;
const GET_USERS: u32 = <functions::users::GetUsers as Identifiable>::CONSTRUCTOR_ID;
const GET_STATE: u32 = <functions::updates::GetState as Identifiable>::CONSTRUCTOR_ID;
const GET_DIFFERENCE: u32 = <functions::updates::GetDifference as Identifiable>::CONSTRUCTOR_ID;

const CONTAINER_MAX: usize = 100;

/// What the server has seen, and how it fails next, shared with the test.
#[derive(Default)]
pub struct Shared {
    connections: AtomicU32,
    /// Application `ping`s received, in order of arrival.
    pings: Mutex<Vec<i64>>,
    /// `pingDelayDisconnect`s received: the connection's own keepalives.
    keepalives: AtomicU32,
    states: AtomicU32,
    state_reqs: AtomicU32,
    differences: AtomicU32,
    /// The last server msg_id handed out, kept across connections: the client remembers every id it has seen,
    /// so a fresh connection must not start them over.
    last_msg_id: AtomicI64,
    /// An application ping the server took but never answered: (msg_id, ping_id).
    held: Mutex<Option<(i64, i64)>>,
    /// End the connection instead of answering the next application ping.
    pub drop_ping: AtomicBool,
    /// Take the next application ping and answer it only when a state request asks about it.
    pub hold_ping: AtomicBool,
    /// Refuse the next application ping with transport error 404.
    pub refuse: AtomicBool,
    /// Batches pushed when `users.getUsers` is answered, while no dispatcher is reading the queue yet.
    pub push_on_me: AtomicU32,
    /// Batches pushed when a difference is answered.
    pub push_on_difference: AtomicU32,
    /// Connections are numbered from 1 as they are accepted; those up to this number answer nothing more.
    muted: AtomicU32,
}

impl Shared {
    pub fn connections(&self) -> u32 {
        self.connections.load(Ordering::Acquire)
    }

    pub fn pings(&self) -> usize {
        self.pings.lock().unwrap().len()
    }

    pub fn keepalives(&self) -> u32 {
        self.keepalives.load(Ordering::Acquire)
    }

    pub fn states(&self) -> u32 {
        self.states.load(Ordering::Acquire)
    }

    pub fn state_reqs(&self) -> u32 {
        self.state_reqs.load(Ordering::Acquire)
    }

    pub fn differences(&self) -> u32 {
        self.differences.load(Ordering::Acquire)
    }

    /// Makes the connections open now answer nothing more, as a link that died without the OS noticing; a
    /// connection made later answers as usual.
    pub fn mute(&self) {
        self.muted.store(self.connections(), Ordering::Release);
    }
}

pub struct FakeDc {
    pub addr: SocketAddr,
    pub shared: Arc<Shared>,
}

impl FakeDc {
    pub fn start(shared: Shared) -> FakeDc {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let shared = Arc::new(shared);
        let server = shared.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let listener = TcpListener::from_std(listener).unwrap();
                while let Ok((stream, _)) = listener.accept().await {
                    stream.set_nodelay(true).unwrap();
                    tokio::spawn(serve(stream, addr, server.clone()));
                }
            });
        });
        FakeDc { addr, shared }
    }

    pub fn session_string(&self) -> String {
        let mut session = SessionData::new(2, AUTH_KEY);
        (session.addr, session.api_id, session.user_id, session.is_bot) = (Some(self.addr), 1, mockdc::SELF_ID, true);
        session_string::export(&session)
    }

    pub fn builder(&self) -> ClientBuilder {
        Client::builder("fake-dc", 1, "hash").session_string(self.session_string())
    }

    pub async fn client(&self) -> Client {
        self.builder().connect().await.unwrap()
    }
}

async fn serve(stream: TcpStream, addr: SocketAddr, shared: Arc<Shared>) {
    let number = shared.connections.fetch_add(1, Ordering::AcqRel) + 1;
    let (mut reader, mut writer) = stream.into_split();
    // The client's default framing: the tag, then length-prefixed packets.
    let mut tag = [0u8; 4];
    if reader.read_exact(&mut tag).await.is_err() || tag != [0xee; 4] {
        return;
    }
    let mut conn = Conn::new(addr, shared);
    loop {
        let Ok(len) = reader.read_u32_le().await else { return };
        let mut packet = vec![0; len as usize];
        if reader.read_exact(&mut packet).await.is_err() {
            return;
        }
        conn.handle_packet(&mut packet);
        if conn.refuse {
            // A 4-byte negative payload is the server refusing the connection: transport error 404.
            let _ = writer.write_all(&4u32.to_le_bytes()).await;
            let _ = writer.write_all(&(-404i32).to_le_bytes()).await;
            // Closing a socket that holds unread bytes from the client (a keepalive, an ack) makes Windows reset the
            // link, and the reset can throw away the 404 before the client reads it; the client then reconnects as
            // after any lost link. So the server stops writing and reads until the client hangs up.
            let _ = writer.shutdown().await;
            let mut rest = [0u8; 1024];
            while matches!(reader.read(&mut rest).await, Ok(n) if n > 0) {}
            return;
        }
        if conn.close {
            return;
        }
        let packets = conn.take_packets();
        // A muted connection still reads and counts what the client sends, but writes nothing back.
        if conn.shared.muted.load(Ordering::Acquire) >= number {
            continue;
        }
        for packet in packets {
            let len = (packet.len() as u32).to_le_bytes();
            if writer.write_all(&len).await.is_err() || writer.write_all(&packet).await.is_err() {
                return;
            }
        }
    }
}

struct Conn {
    addr: SocketAddr,
    auth_key_id: [u8; 8],
    session_id: [u8; 8],
    last_msg_id: i64,
    content: i32,
    pts: i32,
    message_id: i32,
    /// Messages for the next packet: (msg_id, seq_no, body).
    out: Vec<(i64, i32, Vec<u8>)>,
    shared: Arc<Shared>,
    close: bool,
    refuse: bool,
}

impl Conn {
    fn new(addr: SocketAddr, shared: Arc<Shared>) -> Conn {
        let last_msg_id = shared.last_msg_id.load(Ordering::Acquire);
        Conn {
            addr,
            auth_key_id: Sha1::digest(AUTH_KEY)[12..].try_into().unwrap(),
            session_id: [0; 8],
            last_msg_id,
            content: 0,
            pts: 1,
            message_id: 0,
            out: Vec::new(),
            shared,
            close: false,
            refuse: false,
        }
    }

    fn msg_id(&mut self) -> i64 {
        self.last_msg_id = (self.last_msg_id + 4).max((unix_now() << 32) | 1);
        self.shared.last_msg_id.fetch_max(self.last_msg_id, Ordering::AcqRel);
        self.last_msg_id
    }

    fn reply(&mut self, body: Vec<u8>) {
        let (msg_id, seq) = (self.msg_id(), self.content * 2 + 1);
        self.content += 1;
        self.out.push((msg_id, seq, body));
    }

    /// A service message, which needs no ack.
    fn service(&mut self, body: Vec<u8>) {
        let msg_id = self.msg_id();
        self.out.push((msg_id, 0, body));
    }

    fn rpc_result(&mut self, req_msg_id: i64, result: &[u8]) {
        let mut body = Vec::with_capacity(12 + result.len());
        body.extend_from_slice(&RPC_RESULT.to_le_bytes());
        body.extend_from_slice(&req_msg_id.to_le_bytes());
        body.extend_from_slice(result);
        self.reply(body);
    }

    fn push(&mut self, text: &str) {
        let date = unix_now() as i32;
        self.pts += 1;
        self.message_id += 1;
        let update = types::UpdateNewMessage {
            message: mockdc::message(self.message_id, date, text),
            pts: self.pts,
            pts_count: 1,
        };
        let updates = base::Updates::Updates(Box::new(types::Updates {
            updates: vec![base::Update::UpdateNewMessage(Box::new(update))],
            users: vec![mockdc::user(mockdc::SENDER_ID, false)],
            chats: vec![mockdc::group()],
            date,
            seq: 0,
        }));
        self.reply(updates.to_bytes());
    }

    fn handle(&mut self, msg_id: i64, body: &[u8]) {
        let date = unix_now() as i32;
        let Some(id) = le_u32(body, 0) else { return };
        match id {
            MSGS_ACK => {}
            PING => {
                let ping_id = le_i64(body, 4).unwrap_or(0);
                self.shared.pings.lock().unwrap().push(ping_id);
                if self.shared.drop_ping.swap(false, Ordering::AcqRel) {
                    self.close = true;
                } else if self.shared.hold_ping.swap(false, Ordering::AcqRel) {
                    *self.shared.held.lock().unwrap() = Some((msg_id, ping_id));
                } else if self.shared.refuse.swap(false, Ordering::AcqRel) {
                    self.refuse = true;
                } else {
                    self.reply(base::Pong::Pong(Box::new(types::Pong { msg_id, ping_id })).to_bytes());
                }
            }
            // A silent server: no pong.
            PING_DELAY_DISCONNECT => {
                self.shared.keepalives.fetch_add(1, Ordering::AcqRel);
            }
            INVOKE_WITH_LAYER => self.handle(msg_id, body.get(8..).unwrap_or_default()),
            INIT_CONNECTION => match init_connection_query(body) {
                Some(query) => self.handle(msg_id, query),
                None => self.rpc_result(msg_id, &unsupported(id)),
            },
            GET_CONFIG => {
                let config = mockdc::config(self.addr, date);
                self.rpc_result(msg_id, &config.to_bytes());
            }
            GET_USERS => {
                self.rpc_result(msg_id, &vec![mockdc::user(mockdc::SELF_ID, true)].to_bytes());
                for _ in 0..self.shared.push_on_me.swap(0, Ordering::AcqRel) {
                    self.push("lost");
                }
            }
            GET_STATE => {
                self.shared.states.fetch_add(1, Ordering::AcqRel);
                let state = types::updates::State { pts: self.pts, qts: 0, date, seq: 0, unread_count: 0 };
                self.rpc_result(msg_id, &base::updates::State::State(Box::new(state)).to_bytes());
            }
            GET_DIFFERENCE => {
                self.shared.differences.fetch_add(1, Ordering::AcqRel);
                let empty = types::updates::DifferenceEmpty { date, seq: 0 };
                self.rpc_result(msg_id, &base::updates::Difference::DifferenceEmpty(empty).to_bytes());
                for _ in 0..self.shared.push_on_difference.swap(0, Ordering::AcqRel) {
                    self.push("after");
                }
            }
            MSGS_STATE_REQ => {
                self.shared.state_reqs.fetch_add(1, Ordering::AcqRel);
                let Ok(base::MsgsStateReq::MsgsStateReq(request)) = base::MsgsStateReq::from_bytes(body) else {
                    return;
                };
                let held = *self.shared.held.lock().unwrap();
                let info: Vec<u8> = request
                    .msg_ids
                    .iter()
                    .map(|id| if held.is_some_and(|(held_id, _)| held_id == *id) { 4 } else { 1 })
                    .collect();
                self.service(types::MsgsStateInfo { req_msg_id: msg_id, info }.to_bytes());
                if let Some((held_id, ping_id)) = held {
                    // The answer went with the link: send it again now the client asked.
                    self.reply(base::Pong::Pong(Box::new(types::Pong { msg_id: held_id, ping_id })).to_bytes());
                }
            }
            _ => self.rpc_result(msg_id, &unsupported(id)),
        }
    }

    fn handle_packet(&mut self, packet: &mut [u8]) {
        self.close = false;
        self.refuse = false;
        let Some((msg_id, body)) = self.open(packet) else { return };
        let body = &packet[body];
        if le_u32(body, 0) == Some(msg_container::ID) {
            for message in msg_container::parse(body).unwrap_or_default() {
                self.handle(message.msg_id, message.body);
            }
        } else {
            self.handle(msg_id, body);
        }
    }

    fn take_packets(&mut self) -> Vec<Vec<u8>> {
        let out = std::mem::take(&mut self.out);
        let mut packets = Vec::new();
        for chunk in out.chunks(CONTAINER_MAX) {
            let packet = if let [(msg_id, seq, body)] = chunk {
                seal::seal(&AUTH_KEY, &self.auth_key_id, &self.session_id, *msg_id, *seq, body)
            } else {
                let mut body = Vec::with_capacity(8 + chunk.iter().map(|m| 16 + m.2.len()).sum::<usize>());
                body.extend_from_slice(&msg_container::ID.to_le_bytes());
                body.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
                for (msg_id, seq, message) in chunk {
                    body.extend_from_slice(&msg_id.to_le_bytes());
                    body.extend_from_slice(&seq.to_le_bytes());
                    body.extend_from_slice(&(message.len() as u32).to_le_bytes());
                    body.extend_from_slice(message);
                }
                let msg_id = self.msg_id();
                seal::seal(&AUTH_KEY, &self.auth_key_id, &self.session_id, msg_id, self.content * 2, &body)
            };
            packets.push(packet);
        }
        packets
    }

    /// Decrypts a client packet and returns (msg_id, body), learning the session id from it.
    fn open(&mut self, packet: &mut [u8]) -> Option<(i64, Range<usize>)> {
        if packet.len() < 24 + 32 || (packet.len() - 24) % 16 != 0 || packet[..8] != self.auth_key_id {
            return None;
        }
        let msg_key: [u8; 16] = packet[8..24].try_into().unwrap();
        let (key, iv) = warpcrypto::kdf(&AUTH_KEY, &msg_key, true);
        warpcrypto::ige256_decrypt(&mut packet[24..], &key, &iv).ok()?;
        let check = Sha256::new().chain_update(&AUTH_KEY[88..120]).chain_update(&packet[24..]).finalize();
        if check[8..24] != msg_key {
            return None;
        }
        self.session_id = packet[32..40].try_into().unwrap();
        let len = le_u32(packet, 52)? as usize;
        (56 + len <= packet.len()).then(|| (le_i64(packet, 40).unwrap(), 56..56 + len))
    }
}

fn unsupported(id: u32) -> Vec<u8> {
    let message = format!("UNSUPPORTED_{id:08x}").into_bytes();
    base::RpcError::RpcError(Box::new(types::RpcError { error_code: 400, error_message: message })).to_bytes()
}

/// The query inside `initConnection`, or `None` if it carries a proxy or params we don't parse.
fn init_connection_query(body: &[u8]) -> Option<&[u8]> {
    if le_u32(body, 4)? & 3 != 0 {
        return None;
    }
    let mut rest = body.get(12..)?;
    for _ in 0..6 {
        Vec::<u8>::deserialize(&mut rest).ok()?;
    }
    Some(rest)
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

fn le_u32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().unwrap()))
}

fn le_i64(b: &[u8], at: usize) -> Option<i64> {
    Some(i64::from_le_bytes(b.get(at..at + 8)?.try_into().unwrap()))
}
