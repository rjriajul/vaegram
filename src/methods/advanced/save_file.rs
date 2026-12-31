use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicI32;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};

use crate::Client;
use crate::crypto::random;
use crate::errors::{Error, Result};
use crate::raw::{Identifiable, Serializable, base, functions, types};
use crate::session::Session;
use crate::session::pacer::{Direction, LARGE, Pace, Pacer, Plan};
use crate::session::transfer::{
    PartBody, Progress, Report, invoke_saved_part, part_timeout, take, try_join_all, workers,
};
use crate::types::Upload;

// https://core.telegram.org/api/files#uploading-files
const PART_SIZE: u64 = 512 * 1024;
const BIG_FILE_SIZE: u64 = 10 * 1024 * 1024;
const MAX_PARTS: u64 = 4000;
const MAX_PARTS_PREMIUM: u64 = 8000;

#[must_use = "a request does nothing until it is awaited"]
pub(crate) struct SaveFile<'a> {
    client: &'a Client,
    input: Input<'a>,
    progress: Option<Report<'a>>,
}

enum Input<'a> {
    Upload(Upload<'a>),
    Stream { reader: Pin<Box<dyn AsyncRead + Send + 'a>>, size: u64, name: &'a str },
}

impl Client {
    pub(crate) fn save_file<'a>(&'a self, file: impl Into<Upload<'a>>) -> SaveFile<'a> {
        SaveFile { client: self, input: Input::Upload(file.into()), progress: None }
    }

    pub(crate) fn save_stream<'a>(
        &'a self,
        stream: impl AsyncRead + Send + 'a,
        size: u64,
        name: &'a str,
    ) -> SaveFile<'a> {
        let input = Input::Stream { reader: Box::pin(stream), size, name };
        SaveFile { client: self, input, progress: None }
    }
}

impl<'a> SaveFile<'a> {
    pub(crate) fn progress(mut self, progress: Option<Report<'a>>) -> Self {
        self.progress = progress;
        self
    }

    async fn send(self) -> Result<base::InputFile> {
        let (source, size, name) = match self.input {
            Input::Upload(upload @ Upload::Path(path)) => {
                let disk = tokio::fs::File::open(path).await?;
                let size = disk.metadata().await?.len();
                (Source::File(Arc::new(disk.into_std().await)), size, upload.name())
            }
            Input::Upload(upload @ Upload::Bytes { data, .. }) => {
                (Source::Bytes(data), data.len() as u64, upload.name())
            }
            Input::Stream { reader, size, name } => (Source::Stream(tokio::sync::Mutex::new(reader)), size, name),
        };
        // Checked before the limits: looking up Premium can cost a request.
        if size == 0 {
            return Err(Error::FileSize { size: 0, limit: MAX_PARTS * PART_SIZE });
        }
        let _slot = self.client.upload_slot().await;
        let ((parts, workers, connections), plan) = self.client.upload_limits(size).await?;
        let home = self.client.dc(self.client.session().dc_id())?;
        let lease = self.client.transfer_sessions(home, connections).await?;
        let sessions = &lease.sessions;
        // A connection carries its share of the workers' parts at once, more of them when it opened fewer.
        let timeout = part_timeout(workers.div_ceil(sessions.len()) as u64 * PART_SIZE);
        let (big, id) = (size > BIG_FILE_SIZE, i64::from_le_bytes(random()));
        let upload = Parts { source, size, count: parts, big, id, timeout };
        let (next, progress) = (AtomicI32::new(0), Progress::new(self.progress, size));
        let pacer = self.client.pacer(home.id, Direction::Upload, plan);
        let send = |i: usize| upload.send(&sessions[i % sessions.len()], &next, &progress, pacer.as_ref());
        try_join_all((0..workers).map(send)).await?;
        Ok(upload.input_file(name))
    }
}

into_future!(SaveFile, base::InputFile);

impl Client {
    /// The parts, workers and connections of an upload of `size` bytes, and the plan they come from.
    async fn upload_limits(&self, size: u64) -> Result<((i32, usize, usize), Plan)> {
        let limits = |premium| -> Result<((i32, usize, usize), Plan)> {
            let parts = part_count(size, premium)?;
            let plan = self.transfer_plan(Direction::Upload, premium, Some(size));
            let workers = workers(parts, PART_SIZE, plan.shape.in_flight(PART_SIZE));
            Ok(((parts, workers, workers.min(plan.shape.connections)), plan))
        };
        // A file of a few parts goes the same way with Premium, so it doesn't wait for the lookup.
        if size < LARGE {
            let regular = limits(false)?;
            if regular.0 == limits(true)?.0 {
                return Ok(regular);
            }
        }
        match self.is_premium().await {
            Err(e) if size > MAX_PARTS * PART_SIZE => Err(e),
            premium => limits(premium.unwrap_or(false)),
        }
    }
}

fn part_count(size: u64, premium: bool) -> Result<i32> {
    let limit = if premium { MAX_PARTS_PREMIUM } else { MAX_PARTS } * PART_SIZE;
    if size == 0 || size > limit {
        return Err(Error::FileSize { size, limit });
    }
    Ok(size.div_ceil(PART_SIZE) as i32)
}

enum Source<'a> {
    // Shared with the blocking threads that read it: each part is read at its own offset, so the workers don't wait
    // for each other's.
    File(Arc<std::fs::File>),
    Stream(tokio::sync::Mutex<Pin<Box<dyn AsyncRead + Send + 'a>>>),
    Bytes(&'a [u8]),
}

/// Fills `buf` from byte `at` of `file` on, wherever its cursor is.
#[cfg(unix)]
fn read_whole_at(file: &std::fs::File, buf: &mut [u8], at: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, at)
}

#[cfg(windows)]
fn read_whole_at(file: &std::fs::File, mut buf: &mut [u8], mut at: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, at) {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                at += n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

// No positional read here, so a cursor serves one part at a time, as for the writes of a download.
#[cfg(not(any(unix, windows)))]
fn read_whole_at(mut file: &std::fs::File, buf: &mut [u8], at: u64) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    static CURSOR: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // The lock guards no data, so a panic elsewhere while holding it leaves nothing to distrust.
    let _one_at_a_time = CURSOR.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    file.seek(SeekFrom::Start(at))?;
    file.read_exact(buf)
}

struct Parts<'a> {
    source: Source<'a>,
    size: u64,
    count: i32,
    big: bool,
    id: i64,
    timeout: Duration,
}

impl<'p> Parts<'p> {
    fn len(&self, part: i32) -> usize {
        (self.size - part as u64 * PART_SIZE).min(PART_SIZE) as usize
    }

    /// The next part to send. A stream's comes with its bytes, as it can be read only once and in order: the part number
    /// is taken under the lock.
    async fn next(&self, next: &AtomicI32) -> Result<Option<Part<'_, 'p>>> {
        let Source::Stream(reader) = &self.source else {
            return Ok(take(next, self.count).map(|part| Part { of: self, part, read: Vec::new() }));
        };
        let mut reader = reader.lock().await;
        let Some(part) = take(next, self.count) else { return Ok(None) };
        let mut read = vec![0; self.len(part)];
        reader.read_exact(&mut read).await?;
        Ok(Some(Part { of: self, part, read }))
    }

    async fn send(
        &self,
        session: &Session,
        next: &AtomicI32,
        progress: &Progress<'_>,
        pacer: Option<&Arc<Pacer>>,
    ) -> Result<()> {
        while let Some(part) = self.next(next).await? {
            let len = self.len(part.part);
            let pace = Pace { pacer, bytes: len as u64, gated: false };
            if self.big {
                type Save = functions::upload::SaveBigFilePart;
                invoke_saved_part::<Save>(session, &part, self.timeout, pace, part.part).await?;
            } else {
                type Save = functions::upload::SaveFilePart;
                invoke_saved_part::<Save>(session, &part, self.timeout, pace, part.part).await?;
            }
            progress.add(len);
        }
        Ok(())
    }

    fn input_file(&self, name: &str) -> base::InputFile {
        let (id, parts, name) = (self.id, self.count, name.to_owned());
        if self.big {
            base::InputFile::InputFileBig(Box::new(types::InputFileBig { id, parts, name }))
        } else {
            base::InputFile::InputFile(Box::new(types::InputFile { id, parts, name, md5_checksum: String::new() }))
        }
    }
}

/// One part of an upload.
struct Part<'a, 'p> {
    of: &'a Parts<'p>,
    part: i32,
    /// A stream's bytes.
    read: Vec<u8>,
}

impl PartBody for Part<'_, '_> {
    /// `upload.saveFilePart` or `upload.saveBigFilePart` with the part read straight into it, so its bytes are in memory
    /// once.
    async fn body(&self) -> Result<Vec<u8>> {
        let (of, len) = (self.of, self.of.len(self.part));
        let mut body = Vec::with_capacity(len + 32);
        if of.big {
            functions::upload::SaveBigFilePart::CONSTRUCTOR_ID.serialize(&mut body);
        } else {
            functions::upload::SaveFilePart::CONSTRUCTOR_ID.serialize(&mut body);
        }
        of.id.serialize(&mut body);
        self.part.serialize(&mut body);
        if of.big {
            of.count.serialize(&mut body);
        }
        let start = self.part as usize * PART_SIZE as usize;
        match &of.source {
            Source::Stream(_) => self.read.serialize(&mut body),
            Source::Bytes(data) => data[start..start + len].serialize(&mut body),
            Source::File(file) => {
                let at = begin_bytes(&mut body, len);
                let file = file.clone();
                let read = move || read_whole_at(&file, &mut body[at..at + len], start as u64).map(|()| body);
                body = tokio::task::spawn_blocking(read).await.map_err(std::io::Error::other)??;
            }
        }
        Ok(body)
    }
}

/// Adds a TL `bytes` field of `len` zeros to `body` and returns where they start.
fn begin_bytes(body: &mut Vec<u8>, len: usize) -> usize {
    let start = body.len();
    let header = if len < 254 {
        body.push(len as u8);
        1
    } else {
        body.push(254);
        body.extend_from_slice(&(len as u32).to_le_bytes()[..3]);
        4
    };
    body.resize(start + (header + len).next_multiple_of(4), 0);
    start + header
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicI32;
    use std::time::Duration;

    use super::{BIG_FILE_SIZE, MAX_PARTS, MAX_PARTS_PREMIUM, PART_SIZE, Parts, Source, part_count};
    use crate::Client;
    use crate::client::Transmissions;
    use crate::errors::{Error, RpcError};
    use crate::raw::functions::upload::{SaveBigFilePart, SaveFilePart};
    use crate::raw::functions::users::GetUsers;
    use crate::raw::{Identifiable, Serializable, base, types};
    use crate::session::transfer::{MIN_PART_TIMEOUT, PartBody, try_join_all};
    use crate::types::Upload;

    fn premium_user() -> Vec<u8> {
        let mut user = Vec::new();
        for word in [1u32 << 28, 0] {
            word.serialize(&mut user);
        }
        7i64.serialize(&mut user);
        let user = types::User::deserialize_bare(&mut &user[..]).unwrap();
        let mut reply = Vec::new();
        vec![base::User::User(Box::new(user))].serialize(&mut reply);
        reply
    }

    #[tokio::test]
    async fn uploads_with_regular_limits_when_the_account_lookup_fails() {
        let failed = Err(Error::Rpc(RpcError::parse(500, "INTERNAL")));
        let (client, mut sent) = Client::scripted_raw(vec![failed, Ok(premium_user())]);
        client.0.me.lock().unwrap().is_bot = false;
        let get_users = GetUsers::CONSTRUCTOR_ID.to_le_bytes();
        let mut lookups = || std::iter::from_fn(|| sent.try_recv().ok()).filter(|b| b[..4] == get_users).count();
        let big = MAX_PARTS * PART_SIZE + 1;

        assert_eq!(client.upload_limits(3 << 20).await.unwrap().0, (6, 6, 4));
        assert!(matches!(client.upload_limits(big).await, Ok(((4001, 8, 8), _))));
        assert_eq!(lookups(), 2);
        assert_eq!(client.upload_limits(3 << 20).await.unwrap().0, (6, 6, 6));
        assert_eq!(lookups(), 0);

        client.0.events.reconnected();
        assert!(matches!(client.upload_limits(big).await, Err(Error::Disconnected)));
        assert_eq!(lookups(), 1);
    }

    #[test]
    fn counts_512k_parts_up_to_the_account_limit() {
        assert!(matches!(part_count(0, false), Err(Error::FileSize { size: 0, .. })));
        let count = |size| part_count(size, false).unwrap();
        assert_eq!(
            (count(1), count(PART_SIZE), count(PART_SIZE + 1), count(BIG_FILE_SIZE), count(BIG_FILE_SIZE + 1)),
            (1, 1, 2, 20, 21)
        );
        assert_eq!(count(MAX_PARTS * PART_SIZE), 4000);
        assert!(matches!(part_count(MAX_PARTS * PART_SIZE + 1, false), Err(Error::FileSize { .. })));
        assert_eq!(part_count(MAX_PARTS * PART_SIZE + 1, true).unwrap(), 4001);
        assert!(matches!(part_count(MAX_PARTS_PREMIUM * PART_SIZE + 1, true), Err(Error::FileSize { .. })));
    }

    fn stream(data: &[u8]) -> Source<'_> {
        Source::Stream(tokio::sync::Mutex::new(Box::pin(data)))
    }

    async fn split(data: &[u8]) -> Vec<usize> {
        split_from(Source::Bytes(data), data).await
    }

    async fn split_from(source: Source<'_>, data: &[u8]) -> Vec<usize> {
        let count = part_count(data.len() as u64, false).unwrap();
        let big = data.len() as u64 > BIG_FILE_SIZE;
        let parts = Parts { source, size: data.len() as u64, count, big, id: 7, timeout: MIN_PART_TIMEOUT };
        let (next, mut sizes) = (AtomicI32::new(0), Vec::new());
        while let Some(part) = parts.next(&next).await.unwrap() {
            let (file_id, file_part) = (7, sizes.len() as i32);
            assert_eq!(part.part, file_part);
            let bytes = data.chunks(PART_SIZE as usize).nth(sizes.len()).unwrap().to_vec();
            sizes.push(bytes.len());
            let request = if big {
                SaveBigFilePart { file_id, file_part, file_total_parts: count, bytes }.to_bytes()
            } else {
                SaveFilePart { file_id, file_part, bytes }.to_bytes()
            };
            // A part sent again is made anew.
            for _ in 0..2 {
                assert!(part.body().await.unwrap() == request, "part {file_part} differs");
            }
        }
        assert_eq!(sizes.len() as i32, count);
        sizes
    }

    #[tokio::test]
    async fn reads_parts_in_order() {
        let part = PART_SIZE as usize;
        assert_eq!(split(b"a").await, [1]);
        assert_eq!(split(&vec![1; part]).await, [part]);
        assert_eq!(split(&vec![1; part + 1]).await, [part, 1]);
        let big = split(&vec![2; BIG_FILE_SIZE as usize + 1]).await;
        assert_eq!((big.len(), big[20]), (21, 1));
    }

    #[tokio::test]
    async fn reads_a_stream_in_part_order() {
        let part = PART_SIZE as usize;
        let data: Vec<u8> = (0..part + 1).map(|i| i as u8).collect();
        assert_eq!(split_from(stream(&data[..1]), &data[..1]).await, [1]);
        assert_eq!(split_from(stream(&data[..part]), &data[..part]).await, [part]);
        assert_eq!(split_from(stream(&data), &data).await, [part, 1]);
    }

    #[tokio::test]
    async fn reads_a_file_into_its_requests() {
        let path = std::env::temp_dir().join(format!("vaegram-parts-{}", std::process::id()));
        let part = PART_SIZE as usize;
        for len in [1, 253, 254, 255, part - 1, part, part + 1, BIG_FILE_SIZE as usize + 253] {
            let data: Vec<u8> = (0..len).map(|i| (i * 7 + i / part) as u8).collect();
            std::fs::write(&path, &data).unwrap();
            let sizes = split_from(Source::File(Arc::new(std::fs::File::open(&path).unwrap())), &data).await;
            assert_eq!(sizes.iter().sum::<usize>(), len);
        }
        // The file got shorter since its size was read.
        let source = Source::File(Arc::new(std::fs::File::open(&path).unwrap()));
        std::fs::write(&path, b"short").unwrap();
        let parts = Parts { source, size: 10, count: 1, big: false, id: 7, timeout: MIN_PART_TIMEOUT };
        let e = parts.next(&AtomicI32::new(0)).await.unwrap().unwrap().body().await.err();
        assert!(matches!(&e, Some(Error::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof), "{e:?}");
        drop(parts);
        std::fs::remove_file(&path).unwrap();
    }

    #[tokio::test]
    async fn a_short_stream_fails_with_unexpected_eof() {
        let source = stream(b"hello");
        let parts = Parts { source, size: 10, count: 1, big: false, id: 7, timeout: MIN_PART_TIMEOUT };
        let e = parts.next(&AtomicI32::new(0)).await.err();
        assert!(matches!(&e, Some(Error::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof), "{e:?}");
    }

    #[tokio::test]
    async fn a_file_of_a_few_parts_goes_without_looking_premium_up() {
        let (client, mut sent) = Client::scripted_raw((0..4).map(|_| Ok(true.to_bytes())).collect());
        {
            let mut me = client.0.me.lock().unwrap();
            (me.is_bot, me.premium) = (false, None);
        }
        on_eight(&client);
        client.save_file(Upload::bytes("a.jpg", &vec![1; 4 * PART_SIZE as usize])).await.unwrap();
        let get_users = GetUsers::CONSTRUCTOR_ID.to_le_bytes();
        let sent: Vec<_> = std::iter::from_fn(|| sent.try_recv().ok()).collect();
        assert_eq!((sent.len(), sent.iter().filter(|b| b[..4] == get_users).count()), (4, 0));
    }

    #[tokio::test]
    async fn an_empty_upload_is_refused_before_any_request() {
        let (client, mut sent) = Client::recording_raw();
        {
            let mut me = client.0.me.lock().unwrap();
            (me.is_bot, me.premium) = (false, None);
        }
        let empty = [client.save_file(Upload::bytes("a.txt", b"")).await, client.save_stream(&b""[..], 0, "a").await];
        for e in empty {
            assert!(matches!(e, Err(Error::FileSize { size: 0, .. })), "{e:?}");
        }
        assert!(sent.try_recv().is_err());
    }

    #[tokio::test]
    async fn an_upload_waits_for_a_free_slot_but_an_empty_one_does_not() {
        let (mut client, mut sent) = Client::recording_raw();
        Arc::get_mut(&mut client.0).unwrap().transmissions = Some(Transmissions::new(1));
        {
            let mut me = client.0.me.lock().unwrap();
            (me.is_bot, me.premium) = (false, None);
        }
        let held = client.upload_slot().await;
        let waiting = tokio::spawn({
            let client = client.clone();
            async move { client.save_file(Upload::bytes("a.txt", b"x")).await.map(drop) }
        });
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert!(!waiting.is_finished() && sent.try_recv().is_err(), "the upload ran without a slot");
        let empty = client.save_file(Upload::bytes("a.txt", b"")).await;
        assert!(matches!(empty, Err(Error::FileSize { size: 0, .. })), "{empty:?}");
        drop(held);
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert!(sent.try_recv().is_ok(), "the upload didn't start once the slot was free");
        waiting.abort();
    }

    #[test]
    fn switches_to_big_files_above_10_mb() {
        let file = |size: u64| {
            let big = size > BIG_FILE_SIZE;
            let count = part_count(size, false).unwrap();
            Parts { source: Source::Bytes(&[]), size, count, big, id: 7, timeout: MIN_PART_TIMEOUT }.input_file("a.bin")
        };
        let base::InputFile::InputFile(small) = file(BIG_FILE_SIZE) else { panic!("10 MB is still a small file") };
        assert_eq!((small.id, small.parts, small.name.as_str(), small.md5_checksum.as_str()), (7, 20, "a.bin", ""));
        assert!(matches!(file(BIG_FILE_SIZE + 1), base::InputFile::InputFileBig(f) if f.parts == 21));
    }

    /// Puts 8 connections to `client`'s home DC in its pool, all its session.
    fn on_eight(client: &Client) {
        let home = client.dc(client.session().dc_id()).unwrap();
        for _ in 0..8 {
            client.0.transfers.insert(home, &client.session());
        }
    }

    /// When each of the first `n` requests reached the session behind `sent`, after `start`.
    async fn sent_after(
        sent: &mut tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
        start: tokio::time::Instant,
        n: usize,
    ) -> Vec<Duration> {
        let mut at = Vec::new();
        while at.len() < n && sent.recv().await.is_some() {
            at.push(start.elapsed());
        }
        at
    }

    /// Uploads 16 parts, 8 MiB, from `client` on 8 connections, all its session, and returns when each part went.
    async fn sixteen_parts(client: &Client, sent: &mut tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>) -> Vec<Duration> {
        on_eight(client);
        let (start, data) = (tokio::time::Instant::now(), vec![1; 16 * PART_SIZE as usize]);
        let upload = async { client.save_file(Upload::bytes("a.bin", &data)).await };
        let (file, sent_at) = tokio::join!(upload, sent_after(sent, start, 16));
        assert!(matches!(file, Ok(base::InputFile::InputFile(f)) if f.parts == 16));
        sent_at
    }

    #[tokio::test(start_paused = true)]
    async fn a_bots_parts_go_two_to_a_connection_at_its_pace() {
        let (client, mut sent) = Client::scripted_raw((0..16).map(|_| Ok(true.to_bytes())).collect());
        // 16 parts in flight on 8 connections.
        assert_eq!(client.upload_limits(20 << 20).await.unwrap().0, (40, 16, 8));
        // A part's time at 28 MiB/s, 18 ms.
        let part_time = Duration::from_nanos(PART_SIZE * 1_000_000_000 / (28 << 20));
        for (k, at) in sixteen_parts(&client, &mut sent).await.into_iter().enumerate() {
            let turn = part_time * k as u32;
            assert!(turn <= at && at <= turn + Duration::from_millis(1), "part {k} went at {at:?}, not {turn:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_premium_accounts_upload_is_not_paced() {
        let (client, mut sent) = Client::scripted_raw((0..16).map(|_| Ok(true.to_bytes())).collect());
        {
            let mut me = client.0.me.lock().unwrap();
            (me.is_bot, me.premium) = (false, Some(true));
        }
        assert_eq!(sixteen_parts(&client, &mut sent).await, [Duration::ZERO; 16]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_bots_small_uploads_at_once_all_go_at_once() {
        let (client, mut sent) = Client::scripted_raw((0..20).map(|_| Ok(true.to_bytes())).collect());
        on_eight(&client);
        // Under 8 MiB a bot's upload goes as a user's: 2 parts each on 2 connections, unpaced.
        assert_eq!(client.upload_limits(1 << 20).await.unwrap().0, (2, 2, 2));
        let (start, data) = (tokio::time::Instant::now(), vec![1u8; 1 << 20]);
        let (client, data) = (&client, &data[..]);
        let upload = |_| async move { client.save_file(Upload::bytes("a.jpg", data)).await };
        let uploads = try_join_all((0..10).map(upload));
        let (files, sent_at) = tokio::join!(uploads, sent_after(&mut sent, start, 20));
        assert_eq!(files.unwrap().len(), 10);
        assert_eq!(sent_at, [Duration::ZERO; 20]);
    }

    fn user_client(replies: Vec<crate::Result<Vec<u8>>>) -> (Client, tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>) {
        let (client, sent) = Client::scripted_raw(replies);
        {
            let mut me = client.0.me.lock().unwrap();
            (me.is_bot, me.premium) = (false, Some(false));
        }
        (client, sent)
    }

    #[tokio::test(start_paused = true)]
    async fn a_part_answered_false_is_sent_again() {
        let (client, mut sent) = user_client(vec![Ok(false.to_bytes()), Ok(true.to_bytes())]);
        let file = client.save_file(Upload::bytes("a.txt", b"x")).await;
        assert!(matches!(&file, Ok(base::InputFile::InputFile(f)) if f.parts == 1), "{file:?}");
        assert_eq!(std::iter::from_fn(|| sent.try_recv().ok()).count(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_part_always_answered_false_fails_after_the_bound_naming_the_part() {
        let (client, mut sent) = user_client((0..10).map(|_| Ok(false.to_bytes())).collect());
        let e = client.save_file(Upload::bytes("a.txt", b"x")).await.unwrap_err();
        assert!(matches!(e, Error::Other(_)) && e.to_string().contains("part 0"), "{e:?}");
        // The first send and six resends.
        assert_eq!(std::iter::from_fn(|| sent.try_recv().ok()).count(), 7);
    }
}
