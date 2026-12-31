use std::future::poll_fn;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::Poll;
use std::time::Duration;

use tokio::sync::{mpsc, watch};

use crate::Client;
use crate::crypto::random;
use crate::errors::{Error, Result};
use crate::raw::{Deserializable, Identifiable, base, functions, types};
use crate::session::cdn::Cdn;
use crate::session::internals::data_center::Dc;
use crate::session::pacer::{Direction, LARGE, Pace, Pacer, Plan, Shape};
use crate::session::transfer::{Lease, Progress, Report, part_timeout, take, try_join_all, workers};
use crate::types::FileLocation;

// https://core.telegram.org/api/files#downloading-files: a limit that divides 1 MB, at offsets that are
// multiples of it, never crosses a 1 MB boundary.
const CHUNK: i32 = 512 * 1024;
/// The most one `upload.getFile` brings, and the size of the blocks of the file it may not cross.
const MAX_CHUNK: i32 = 1024 * 1024;
const MAX_MIGRATIONS: usize = 3;
// Telegram's largest file, 8000 parts of 512 KiB. Reserving the declared size up to this once avoids the copies and
// the 2x capacity of growing by doubling; a size the server overstates costs at most this, and fails as an Err.
const MAX_PREALLOC: usize = 8000 * 512 * 1024;
const TOO_BIG: Error = Error::Unexpected("the file is too big to hold in memory");
const END: u64 = u64::MAX;

fn out_of_memory() -> Error {
    Error::Io(std::io::ErrorKind::OutOfMemory.into())
}

/// A file written beside its destination; dropped without `rename_to`, it deletes itself, so an error and a
/// cancelled future both leave nothing behind.
struct TempFile(Option<PathBuf>);

impl TempFile {
    fn create(destination: &Path) -> std::io::Result<(TempFile, std::fs::File)> {
        let mut name = destination.as_os_str().to_owned();
        name.push(format!(".{:016x}.part", u64::from_le_bytes(random())));
        let path = PathBuf::from(name);
        let file = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
        Ok((TempFile(Some(path)), file))
    }

    async fn rename_to(mut self, destination: &Path) -> Result<()> {
        if let Some(path) = &self.0 {
            tokio::fs::rename(path, destination).await?;
            self.0 = None;
        }
        Ok(())
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Where a file came from, re-read for a fresh file_reference once it expires.
#[derive(Debug, Clone, Copy)]
pub(crate) enum DownloadSource {
    /// A chat and message id.
    Message(i64, i32),
    /// A chat and story id.
    Story(i64, i32),
}

/// Awaiting it collects the file in memory; `.save(path)` writes it to disk, `.stream()` yields chunks.
#[must_use = "a request does nothing until it is awaited"]
pub struct DownloadMedia<'a> {
    client: &'a Client,
    location: Result<FileLocation>,
    source: Option<DownloadSource>,
    progress: Option<Report<'a>>,
    offset: u64,
    limit: Option<u64>,
}

/// Chunks of a download, in file order. Get one from [`DownloadMedia::stream`].
#[must_use = "a stream does nothing until `next()` is awaited"]
pub struct MediaStream<'a> {
    download: Option<Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>>,
    chunks: mpsc::Receiver<Vec<u8>>,
}

impl Client {
    /// Downloads a file from Telegram.
    ///
    /// `media` is a read type such as [`Photo`](crate::types::Photo), a [`FileLocation`] or a `file_id` string.
    /// Awaiting the request returns the whole file as bytes. A file id that doesn't parse fails the request before
    /// anything is sent. An expired file reference fails the download.
    /// [`Message::download`](crate::types::Message::download) and `Story::download` re-read their source once and
    /// retry. When no connection for the file can be opened, it dials again twice before the download fails: at once
    /// after a timeout, and after 1 and 2 seconds when the connection was refused.
    /// [`NoRetries`](crate::session::NoRetries) turns that off.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let bytes = client.download_media("AgACAgQAAxkBAAIAAAA").await?;
    /// # Ok(()) }
    /// ```
    pub fn download_media(&self, media: impl TryInto<FileLocation, Error: Into<Error>>) -> DownloadMedia<'_> {
        DownloadMedia::new(self, media.try_into().map_err(Into::into), None)
    }
}

impl<'a> DownloadMedia<'a> {
    pub(crate) fn new(client: &'a Client, location: Result<FileLocation>, source: Option<DownloadSource>) -> Self {
        DownloadMedia { client, location, source, progress: None, offset: 0, limit: None }
    }

    /// Calls `progress(done, total)` with byte counts after each chunk.
    /// No callback is called unless this is set; `total` is 0 when Telegram gave no size.
    pub fn progress(mut self, progress: impl FnMut(u64, u64) + Send + 'a) -> Self {
        self.progress = Some(Box::new(progress));
        self
    }

    /// Starts at this byte of the file, for a byte range together with [`limit`](Self::limit). An offset at or past
    /// the end gives no bytes.
    pub fn offset(mut self, offset: u64) -> Self {
        self.offset = offset;
        self
    }

    /// Gives at most this many bytes. A range that runs past the end of the file is cut there; 0 gives no bytes and
    /// sends no request.
    pub fn limit(mut self, limit: u64) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Streams the file to `path` instead, creating missing parent directories. An existing file at `path` is
    /// replaced only when the download succeeds, by a new file: a symlink or the permissions of the old one are not
    /// kept. A failed or cancelled download leaves it as it was, and a `path` that is a directory is refused. Don't
    /// pass a name taken from the message as is: the sender chose it, and it can contain `..` or an absolute path.
    pub async fn save(self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        // A bad file id fails before anything touches the disk.
        if self.location.is_err() {
            return self.location.map(drop);
        }
        if path.is_dir() {
            return Err(Error::InvalidArgument("the destination is a directory"));
        }
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        // The file is written next to its destination, so the final rename stays on one filesystem.
        let (temp, file) = TempFile::create(path)?;
        let sink = Sink::File(Arc::new(file));
        // If this is cancelled or a chunk fails, writes already handed to blocking threads finish on their own handle
        // after `temp` deletes the file: Unix unlinks it at once, and Windows deletes it once the last handle closes.
        // The destination is never touched.
        self.download(&sink).await?;
        // A file that is still open can't be renamed over on Windows; every write was awaited, so this closes it.
        drop(sink);
        temp.rename_to(path).await
    }

    /// Yields the file in order while later chunks download; it only downloads while `next()` is awaited.
    /// This replaces awaiting the request: the bytes are read through the returned [`MediaStream`].
    pub fn stream(self) -> MediaStream<'a> {
        let (tx, chunks) = mpsc::channel(1);
        let download = async move {
            let sink = Sink::Stream { sent: watch::channel(0).0, chunks: tx };
            self.download(&sink).await
        };
        MediaStream { download: Some(Box::pin(download)), chunks }
    }

    async fn download(self, sink: &Sink) -> Result<()> {
        let client = self.client;
        #[cfg(feature = "bot-api")]
        if let Some(bot) = client.0.bot_api.as_deref() {
            return self.over_bot_api(bot, sink).await;
        }
        let location = self.location?;
        let size = location.file_size;
        let Some(window) = Window::new(self.offset, self.limit, size.and_then(|s| u64::try_from(s).ok())) else {
            return Ok(());
        };
        let window = window.fitted(size);
        // Held until the download ends; a stream keeps it until it's dropped or finishes.
        let _slot = client.download_slot().await;
        let progress = Progress::new(self.progress, window.len());
        // A bounded range of a big file is as small as the bytes it asks for. Without a size, as for anything
        // fetched by file_id, a download goes as before whatever the account, so it counts as small.
        let bytes = size.map(|_| window.len()).filter(|&n| n > 0);
        let plan = |premium| client.transfer_plan(Direction::Download, premium, bytes);
        let spread = |premium| {
            let shape = plan(premium).shape;
            let workers = workers_in(shape, &window, size);
            (workers, workers.min(shape.connections))
        };
        // A file of a few chunks goes the same way with Premium, so it doesn't wait for the lookup.
        let same = bytes.is_none_or(|bytes| bytes < LARGE) && spread(false) == spread(true);
        let premium = !same && client.is_premium().await.unwrap_or(false);
        let (plan, (workers, connections)) = (plan(premium), spread(premium));
        if let Sink::Stream { sent, .. } = sink {
            sent.send_replace(window.first_offset() as u64);
        }
        let dc_id = location.dc_id.unwrap_or_else(|| client.session().dc_id());
        let chunk = window.chunk;
        let master = Master { client, source: self.source, size, chunk, plan, workers, connections };
        let route = master.route_to(dc_id, location.location).await?;
        let run = Run {
            master,
            route: Mutex::new(route),
            rerouting: tokio::sync::Mutex::new(()),
            cdn: OnceLock::new(),
            cdn_shape: client.0.transfer_settings.cdn_shape(premium),
            window,
            sink,
            progress,
            next: AtomicI32::new(window.first),
        };
        run.all().await
    }

    /// A download of a client in Bot API mode: `getFile`, then the file from the Bot API's file server, cut into the
    /// chunks an MTProto download brings, so every sink takes it the same way.
    #[cfg(feature = "bot-api")]
    async fn over_bot_api(self, bot: &crate::bot_api::Transport, sink: &Sink) -> Result<()> {
        let location = self.location?;
        // A range with no byte sends nothing, as over MTProto.
        if Window::new(self.offset, self.limit, location.file_size.and_then(|s| u64::try_from(s).ok())).is_none() {
            return Ok(());
        }
        let open = || bot.open_file(&location);
        let (mut file, size) = crate::bot_api::media::retrying(self.client, "getFile", open).await?;
        let Some(window) = Window::new(self.offset, self.limit, size.and_then(|s| u64::try_from(s).ok())) else {
            return Ok(());
        };
        let _slot = self.client.download_slot().await;
        let progress = Progress::new(self.progress, window.len());
        let first = window.first_offset() as u64;
        if let Sink::Stream { sent, .. } = sink {
            sent.send_replace(first);
        }
        let chunk = CHUNK as usize;
        // `buf` holds the file from `offset` on, as far as it came.
        let (mut buf, mut offset, mut more) = (Vec::new(), 0u64, true);
        while more && offset < window.end {
            more = file.read_into(&mut buf).await?;
            while buf.len() >= chunk || (!more && !buf.is_empty()) {
                let rest = buf.split_off(buf.len().min(chunk));
                let piece = std::mem::replace(&mut buf, rest);
                let len = piece.len() as u64;
                if offset + len > first && offset < window.end {
                    progress.add(sink.write_at(&window, offset, piece).await?);
                }
                offset += len;
            }
        }
        Ok(())
    }
}

/// How the file's own DC is asked for it, whichever DC that turns out to be.
struct Master<'a> {
    client: &'a Client,
    source: Option<DownloadSource>,
    size: Option<i64>,
    chunk: i32,
    plan: Plan,
    workers: usize,
    connections: usize,
}

/// What a chunk is asked for with. The workers share one: the first of them told that something in it is out of
/// date puts it right for all.
#[derive(Clone)]
struct Route {
    dc_id: i32,
    location: base::InputFileLocation,
    lease: Arc<Lease>,
    // Shared with every download from this DC.
    pacer: Option<Arc<Pacer>>,
    timeout: Duration,
    // Goes up with every change, so one worker's error under an older route changes nothing again.
    changes: usize,
}

/// What an answer said is out of date in a [`Route`].
enum Stale {
    /// The file is in this DC.
    Dc(i32),
    Reference,
    /// The DC no longer takes the key, or the login on it.
    Key,
}

impl Master<'_> {
    async fn route_to(&self, dc_id: i32, location: base::InputFileLocation) -> Result<Route> {
        let lease = self.client.transfer_sessions(self.client.media_dc(dc_id)?, self.connections).await?;
        // A connection carries its share of the workers' chunks at once, more of them when it opened fewer.
        let timeout = part_timeout(self.workers.div_ceil(lease.sessions.len()) as u64 * self.chunk as u64);
        let pacer = self.client.pacer(dc_id, Direction::Download, self.plan);
        Ok(Route { dc_id, location, lease: Arc::new(lease), pacer, timeout, changes: 0 })
    }

    /// `route` with what is `stale` in it put right; `None` when it can't be.
    async fn reroute(&self, mut route: Route, stale: Stale) -> Result<Option<Route>> {
        let changes = route.changes + 1;
        let route = match stale {
            Stale::Dc(dc_id) => self.route_to(dc_id, route.location).await?,
            Stale::Reference => match refresh(self.client, self.source, &mut route.location).await? {
                true => route,
                false => return Ok(None),
            },
            Stale::Key => {
                let dc = self.client.dc(route.dc_id)?;
                self.client.0.transfers.forget_key(dc, route.lease.sessions[0].auth_key());
                self.route_to(route.dc_id, route.location).await?
            }
        };
        Ok(Some(Route { changes, ..route }))
    }
}

/// One download under way, which its workers go through together.
struct Run<'r, 'a> {
    master: Master<'r>,
    route: Mutex<Route>,
    rerouting: tokio::sync::Mutex<()>,
    // Set once the CDN the file's DC named has served a chunk.
    cdn: OnceLock<FromCdn<'r>>,
    cdn_shape: Shape,
    window: Window,
    sink: &'r Sink,
    progress: Progress<'a>,
    next: AtomicI32,
}

impl<'r> Run<'r, '_> {
    async fn all(&self) -> Result<()> {
        let mut total = 0;
        // Whoever reads a stream waits for its first chunk, which would share the link with the ones beside it, so
        // it goes alone. A file or a buffer is worth nothing before its last chunk: all of its workers start at once.
        let alone = matches!(self.sink, Sink::Stream { .. });
        if alone {
            total = self.work(0, 1).await?;
        }
        if !alone || total == self.window.chunk as u64 {
            let workers = (0..self.master.workers).map(|worker| self.work(worker, usize::MAX));
            total += try_join_all(workers).await?.into_iter().sum::<u64>();
        }
        if let Some(size) = self.master.size {
            let first = self.window.first_offset() as u64;
            let end = self.window.at(self.window.bound) as u64;
            if u64::try_from(size).ok().map(|size| end.min(size).saturating_sub(first)) != Some(total) {
                return Err(Error::Unexpected("upload.getFile returned fewer bytes than the file size"));
            }
        }
        Ok(())
    }

    /// Fetches and writes up to `most` chunks, one after another, and returns their bytes.
    async fn work(&self, worker: usize, most: usize) -> Result<u64> {
        let mut total = 0;
        for _ in 0..most {
            // A CDN gets fewer chunks at once than the file's DC, so the workers past its share stop there.
            if self.cdn.get().is_some_and(|cdn| worker >= cdn.workers) {
                break;
            }
            let Some(n) = take(&self.next, self.window.bound) else { break };
            let offset = self.window.at(n);
            let bytes = self.part(worker, n).await?;
            fits(offset, &bytes, self.master.size, self.window.chunk)?;
            let len = bytes.len();
            self.progress.add(self.sink.write_at(&self.window, offset as u64, bytes).await?);
            total += len as u64;
            if len < self.window.chunk as usize {
                break;
            }
        }
        Ok(total)
    }

    /// Chunk `n`. Only the first one tells the file's DC that a CDN will do; when that names one, the rest come from
    /// there from when it serves that chunk on, and from the DC itself until then.
    async fn part(&self, worker: usize, n: i32) -> Result<Vec<u8>> {
        let (client, offset) = (self.master.client, self.window.at(n));
        if n == self.window.first {
            // A CDN connection can't carry the takeout wrapper, and CDNs have no WebSocket endpoint. A CDN serves blocks of
            // 4 KiB, which a precise range needn't keep to.
            let cdn_supported = client.1.is_none() && !client.0.options.uses_websocket() && !self.window.precise;
            let redirect = match self.ask(worker, offset, cdn_supported).await? {
                base::upload::File::File(f) => return Ok(f.bytes),
                base::upload::File::FileCdnRedirect(redirect) => *redirect,
            };
            if let Ok(cdn) = self.open_cdn(redirect).await {
                if let Some(bytes) = cdn.part(worker, offset).await {
                    // Its first request alone carries initConnection, so no other goes out before that is answered.
                    let _ = self.cdn.set(cdn);
                    return Ok(bytes);
                }
            }
        } else if let Some(cdn) = self.cdn.get() {
            if let Some(bytes) = cdn.part(worker, offset).await {
                return Ok(bytes);
            }
        }
        match self.ask(worker, offset, false).await? {
            base::upload::File::File(f) => Ok(f.bytes),
            base::upload::File::FileCdnRedirect(_) => {
                Err(Error::Unexpected("upload.getFile redirected to a CDN without cdn_supported"))
            }
        }
    }

    /// Asks the file's DC for the chunk at `offset`, again when the answer is that the route there is out of date.
    async fn ask(&self, worker: usize, offset: i64, cdn_supported: bool) -> Result<base::upload::File> {
        let client = self.master.client;
        let (mut migrations, mut renewed, mut rekeyed) = (0, false, false);
        loop {
            let Route { dc_id, location, lease, pacer, timeout, changes } = self.route.lock().unwrap().clone();
            let Window { precise, chunk: limit, .. } = self.window;
            let request = functions::upload::GetFile { precise, cdn_supported, location, offset, limit };
            let bytes = chunk_cost(offset, self.master.size, self.window.chunk);
            let pace = Pace { pacer: pacer.as_ref(), bytes, gated: self.master.plan.gated };
            let session = &lease.sessions[worker % lease.sessions.len()];
            let e = match client.invoke_file_part(session, &request, timeout, pace).await {
                Ok(answer) => return read_file(answer),
                Err(e) => e,
            };
            let stale = match &e {
                Error::Rpc(e) if e.is("FILE_MIGRATE") && migrations < MAX_MIGRATIONS => {
                    migrations += 1;
                    Stale::Dc(e.migrate_dc().ok_or(Error::Unexpected("FILE_MIGRATE without a DC number"))?)
                }
                Error::Rpc(e) if e.name.starts_with("FILE_REFERENCE_") && !renewed => {
                    renewed = true;
                    Stale::Reference
                }
                // At home the key is the client's own login, which nothing here can replace.
                e if (e.is_unauthorized() || matches!(e, Error::Transport(404)))
                    && !rekeyed
                    && dc_id != client.session().dc_id() =>
                {
                    rekeyed = true;
                    Stale::Key
                }
                _ => return Err(e),
            };
            let _one_at_a_time = self.rerouting.lock().await;
            let route = self.route.lock().unwrap().clone();
            if route.changes == changes {
                let Some(route) = self.master.reroute(route, stale).await? else { return Err(e) };
                *self.route.lock().unwrap() = route;
            }
        }
    }

    async fn open_cdn(&self, redirect: types::upload::FileCdnRedirect) -> Result<FromCdn<'r>> {
        let (client, size) = (self.master.client, self.master.size);
        let route = self.route.lock().unwrap().clone();
        let cdn = Cdn::new(route.lease.sessions[0].clone(), redirect, (client.0.api_id, &client.0.options))?;
        let dc = client.dc(cdn.dc_id)?;
        let workers = workers_in(self.cdn_shape, &self.window, size);
        // CDN chunks are neither paced nor gated, and get the connections they had before pacing whatever the
        // account, unless the builder set them: nothing is measured on a CDN, and one that floods soon hands its
        // chunks to the master DC.
        let lease = client.cdn_sessions(dc, workers.min(self.cdn_shape.connections)).await?;
        // A CDN part also waits on the master DC's connection for hashes, behind its chunks.
        let timeout =
            part_timeout(workers.div_ceil(lease.sessions.len()) as u64 * self.window.chunk as u64).max(route.timeout);
        let chunk = self.window.chunk;
        Ok(FromCdn { client, cdn, dc, lease, timeout, workers, size, chunk, failed: AtomicBool::new(false) })
    }
}

/// The CDN that holds a copy of the file. The DC that named it is trusted and it isn't, so once it fails in any way
/// (FILE_TOKEN_INVALID, a lost key, a bad hash, a chunk that doesn't fit the known size) that DC serves the chunk that
/// failed and every later one; chunks already written stay as they are.
struct FromCdn<'a> {
    client: &'a Client,
    cdn: Cdn<'a>,
    dc: Dc,
    lease: Lease,
    timeout: Duration,
    workers: usize,
    size: Option<i64>,
    chunk: i32,
    failed: AtomicBool,
}

impl FromCdn<'_> {
    /// `None` when the file's own DC has to serve the chunk.
    async fn part(&self, worker: usize, offset: i64) -> Option<Vec<u8>> {
        if self.failed.load(Ordering::Acquire) {
            return None;
        }
        let session = &self.lease.sessions[worker % self.lease.sessions.len()];
        match self.cdn.part(session, offset, self.chunk, self.timeout).await {
            Ok(bytes) if fits(offset, &bytes, self.size, self.chunk).is_ok() => return Some(bytes),
            Err(Error::Transport(404)) => self.client.forget_cdn(self.dc),
            _ => {}
        }
        self.failed.store(true, Ordering::Release);
        None
    }
}

impl MediaStream<'_> {
    /// Returns the next chunk, `None` at the end, or the error that stopped the download.
    pub async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        poll_fn(|cx| {
            if let Some(download) = &mut self.download {
                if let Poll::Ready(done) = download.as_mut().poll(cx) {
                    self.download = None;
                    if let Err(e) = done {
                        while self.chunks.try_recv().is_ok() {}
                        return Poll::Ready(Err(e));
                    }
                }
            }
            self.chunks.poll_recv(cx).map(Ok)
        })
        .await
    }
}

fn chunk_count(size: Option<i64>) -> Option<i32> {
    size.and_then(|s| u64::try_from(s).ok()).and_then(|s| i32::try_from(s.div_ceil(CHUNK as u64)).ok())
}

/// How many chunks of `window` a download in `shape` keeps in flight: one at a time without a size, since only a
/// short chunk tells the end then.
fn workers_in(shape: Shape, window: &Window, size: Option<i64>) -> usize {
    let parts = window.bound.saturating_sub(window.first);
    chunk_count(size).map_or(1, |_| workers(parts, CHUNK as u64, shape.in_flight(CHUNK as u64)))
}

/// The bytes a chunk at `offset` brings, which is what it waits on a pacer for: `chunk`, less for the file's last one.
fn chunk_cost(offset: i64, size: Option<i64>, chunk: i32) -> u64 {
    let left = size.map_or(i64::from(chunk), |size| size.saturating_sub(offset));
    left.clamp(0, i64::from(chunk)) as u64
}

// A byte range is fetched as the chunks covering it and cut when written.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Window {
    start: u64,
    /// END when neither a limit nor the size bounds it.
    end: u64,
    first: i32,
    bound: i32,
    /// Where chunk 0 starts, and how long each is.
    base: i64,
    chunk: i32,
    /// Whether it is one chunk that starts and ends at any 1 KiB, not at a multiple of its length.
    precise: bool,
}

impl Window {
    #[cfg(test)]
    const ALL: Window = Window { start: 0, end: END, first: 0, bound: i32::MAX, base: 0, chunk: CHUNK, precise: false };

    /// None when the range holds no byte, or starts past any file Telegram stores.
    fn new(offset: u64, limit: Option<u64>, size: Option<u64>) -> Option<Window> {
        let end = limit.map_or(END, |l| offset.saturating_add(l));
        let end = size.map_or(end, |s| end.min(s));
        Window::of(offset, end, CHUNK)
    }

    fn of(start: u64, end: u64, chunk: i32) -> Option<Window> {
        let first = i32::try_from(start / chunk as u64).ok().filter(|_| start < end)?;
        let bound = i32::try_from(end.div_ceil(chunk as u64)).unwrap_or(i32::MAX);
        Some(Window { start, end, first, bound, base: 0, chunk, precise: false })
    }

    /// The same bytes in the chunks that bring them soonest: a range no longer than a chunk alone, when that fetches
    /// less, and a file of unknown size, whose chunks go one at a time, in the longest there are when those are fewer.
    fn fitted(self, size: Option<i64>) -> Window {
        const BLOCK: u64 = MAX_CHUNK as u64;
        let base = self.start / 1024 * 1024;
        let len = self.end.saturating_sub(base).div_ceil(1024).saturating_mul(1024);
        let known_end = size.and_then(|s| u64::try_from(s).ok()).unwrap_or(END);
        let covered = (self.at(self.bound) as u64).min(known_end) - self.first_offset() as u64;
        if len <= CHUNK as u64 && len < covered && base / BLOCK == (base + len - 1) / BLOCK {
            return Window { first: 0, bound: 1, base: base as i64, chunk: len as i32, precise: true, ..self };
        }
        match Window::of(self.start, self.end, MAX_CHUNK) {
            Some(w) if size.is_none() && (self.bound == i32::MAX || w.bound - w.first < self.bound - self.first) => w,
            _ => self,
        }
    }

    /// Where chunk `n` starts.
    fn at(&self, n: i32) -> i64 {
        self.base + i64::from(n) * i64::from(self.chunk)
    }

    /// 0 when unbounded.
    fn len(&self) -> u64 {
        if self.end == END { 0 } else { self.end - self.start }
    }

    fn first_offset(&self) -> i64 {
        self.at(self.first)
    }
}

// With a known size every chunk but the last is full and the last ends at the size, so a short chunk is lost
// bytes, not the end of the file.
fn fits(offset: i64, bytes: &[u8], size: Option<i64>, chunk: i32) -> Result<()> {
    let expected = size.map(|s| s.saturating_sub(offset).clamp(0, i64::from(chunk)));
    if bytes.len() > chunk as usize || expected.is_some_and(|e| bytes.len() as i64 != e) {
        return Err(Error::Unexpected("upload.getFile returned a chunk that doesn't match the file size"));
    }
    Ok(())
}

impl<'a> IntoFuture for DownloadMedia<'a> {
    type Output = Result<Vec<u8>>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let size = self.location.as_ref().ok().and_then(|l| u64::try_from(l.file_size?).ok());
            let capacity = Window::new(self.offset, self.limit, size).map_or(0, |w| w.len());
            let capacity = usize::try_from(capacity).unwrap_or(usize::MAX).min(MAX_PREALLOC);
            let mut out = Vec::new();
            out.try_reserve_exact(capacity).map_err(|_| out_of_memory())?;
            let sink = Sink::Memory(Mutex::new(out));
            self.download(&sink).await?;
            let Sink::Memory(out) = sink else { unreachable!() };
            Ok(out.into_inner().unwrap())
        })
    }
}

/// False when there is no message or story to re-read or it no longer holds this file.
async fn refresh(
    client: &Client,
    source: Option<DownloadSource>,
    location: &mut base::InputFileLocation,
) -> Result<bool> {
    let Some(source) = source else { return Ok(false) };
    let (file_id, reference) = match location {
        base::InputFileLocation::InputPhotoFileLocation(l) => (l.id, &mut l.file_reference),
        base::InputFileLocation::InputDocumentFileLocation(l) => (l.id, &mut l.file_reference),
        _ => return Ok(false),
    };
    let fresh = match source {
        DownloadSource::Message(chat_id, message_id) => {
            let (found, _) = client.get_raw_messages(chat_id, &[message_id]).await?;
            found.into_iter().flatten().find_map(|m| fresh_reference(m.media?, file_id))
        }
        DownloadSource::Story(chat_id, story_id) => {
            let peer = client.resolve_peer(chat_id).await?;
            let request = functions::stories::GetStoriesByID { peer, id: vec![story_id] };
            let base::stories::Stories::Stories(found) = client.invoke(&request).await?;
            found.stories.into_iter().find_map(|item| match item {
                base::StoryItem::StoryItem(s) => fresh_reference(s.media, file_id),
                _ => None,
            })
        }
    };
    let Some(fresh) = fresh else { return Ok(false) };
    *reference = fresh;
    Ok(true)
}

fn fresh_reference(media: base::MessageMedia, file_id: i64) -> Option<Vec<u8>> {
    match media {
        base::MessageMedia::MessageMediaPhoto(m) => match m.photo? {
            base::Photo::Photo(p) if p.id == file_id => Some(p.file_reference),
            _ => None,
        },
        base::MessageMedia::MessageMediaDocument(m) => match m.document? {
            base::Document::Document(d) if d.id == file_id => Some(d.file_reference),
            _ => None,
        },
        _ => None,
    }
}

/// Reads an `upload.getFile` answer. A chunk's bytes stay in the buffer they came in.
fn read_file(mut answer: Vec<u8>) -> Result<base::upload::File> {
    let mut rest = &answer[..];
    if u32::deserialize(&mut rest).is_ok_and(|id| id == types::upload::File::CONSTRUCTOR_ID) {
        let (r#type, mtime) = (Deserializable::deserialize(&mut rest)?, i32::deserialize(&mut rest)?);
        let (header, len) = match *rest {
            [254, a, b, c, ..] => (4, u32::from_le_bytes([a, b, c, 0]) as usize),
            [n, ..] if n < 254 => (1, n as usize),
            _ => return Err(crate::raw::Error::UnexpectedEof.into()),
        };
        let start = answer.len() - rest.len() + header;
        if answer.len() < (start + len).next_multiple_of(4) {
            return Err(crate::raw::Error::UnexpectedEof.into());
        }
        answer.truncate(start + len);
        answer.drain(..start);
        return Ok(base::upload::File::File(Box::new(types::upload::File { r#type, mtime, bytes: answer })));
    }
    Ok(base::upload::File::from_bytes(&answer)?)
}

enum Sink {
    Memory(Mutex<Vec<u8>>),
    // Shared with the blocking threads that write it: each chunk goes to its own offset, so the workers' chunks
    // neither wait for each other nor move a cursor.
    File(Arc<std::fs::File>),
    // Each chunk waits for the ones before it, so a slow chunk holds back at most one per worker.
    Stream { sent: watch::Sender<u64>, chunks: mpsc::Sender<Vec<u8>> },
}

impl Sink {
    /// Writes the part of a chunk at `offset` that falls in `window`, placed relative to its start; returns the bytes
    /// written.
    async fn write_at(&self, window: &Window, offset: u64, mut bytes: Vec<u8>) -> Result<usize> {
        let raw = bytes.len() as u64;
        if window.end != END {
            bytes.truncate(window.end.saturating_sub(offset).min(raw) as usize);
        }
        let head = window.start.saturating_sub(offset).min(bytes.len() as u64) as usize;
        bytes.drain(..head);
        let at = offset.saturating_add(head as u64).saturating_sub(window.start);
        let written = bytes.len();
        match self {
            Sink::Memory(out) => {
                let mut out = out.lock().unwrap();
                let start = usize::try_from(at).map_err(|_| TOO_BIG)?;
                let end = start.checked_add(bytes.len()).ok_or(TOO_BIG)?;
                let more = end.saturating_sub(out.len());
                out.try_reserve(more).map_err(|_| out_of_memory())?;
                // Zeros hold the place of the chunks before this one that are still on their way. What reaches past
                // the end is appended, not zeroed first.
                if out.len() < start {
                    out.resize(start, 0);
                }
                let held = (out.len() - start).min(bytes.len());
                out[start..start + held].copy_from_slice(&bytes[..held]);
                out.extend_from_slice(&bytes[held..]);
            }
            Sink::File(file) => {
                if !bytes.is_empty() {
                    let file = file.clone();
                    // The chunk moves into the write, so its bytes aren't copied again on the way to the disk.
                    let wrote = tokio::task::spawn_blocking(move || write_whole_at(&file, &bytes, at));
                    wrote.await.map_err(std::io::Error::other)??;
                }
            }
            Sink::Stream { sent, chunks } => {
                let mut turn = sent.subscribe();
                let seen = *turn.wait_for(|&s| s == offset || s == END).await.unwrap();
                if seen == END {
                    return Ok(0);
                }
                if written > 0 {
                    let _ = chunks.send(bytes).await;
                }
                let next = offset.saturating_add(raw);
                sent.send_replace(if raw < window.chunk as u64 || next >= window.end { END } else { next });
            }
        }
        Ok(written)
    }
}

/// Writes all of `bytes` at byte `at` of `file`, wherever its cursor is.
#[cfg(unix)]
fn write_whole_at(file: &std::fs::File, bytes: &[u8], at: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, bytes, at)
}

#[cfg(windows)]
fn write_whole_at(file: &std::fs::File, mut bytes: &[u8], mut at: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !bytes.is_empty() {
        match file.seek_write(bytes, at) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                bytes = &bytes[n..];
                at += n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

// No positional write here, so a cursor takes one chunk at a time. The lock is one for the process, not one per file:
// these targets are rare enough that a second sink type isn't worth it, so downloads to different files queue too.
#[cfg(not(any(unix, windows)))]
fn write_whole_at(mut file: &std::fs::File, bytes: &[u8], at: u64) -> std::io::Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    static CURSOR: Mutex<()> = Mutex::new(());
    // The lock guards no data, so a panic elsewhere while holding it leaves nothing to distrust.
    let _one_at_a_time = CURSOR.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    file.seek(SeekFrom::Start(at))?;
    file.write_all(bytes)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::io;
    use std::net::SocketAddr;
    use std::sync::atomic::AtomicI32;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::sync::{mpsc, watch};
    use tokio::time::Instant;

    use super::{
        CHUNK, DownloadMedia, DownloadSource, MAX_CHUNK, MediaStream, Sink, Window, chunk_count, fits, read_file,
    };
    use crate::Client;
    use crate::client::Transmissions;
    use crate::crypto::{aes, sha256};
    use crate::dispatcher::Entities;
    use crate::errors::{Error, Result, RpcError};
    use crate::raw::{Deserializable, Identifiable, Serializable, base, functions, types};
    use crate::session::Session;
    use crate::session::pacer::Lane;
    use crate::session::test_dc::{IMPORT_AUTHORIZATION, TestDc};
    use crate::session::transfer::{take, try_join_all};
    use crate::types::messages_and_media::media::tests::document_media;
    use crate::types::{FileLocation, Message, Story};
    use crate::utils::get_peer;

    #[test]
    fn a_chunk_is_read_like_any_other_answer() {
        for len in [0, 1, 3, 253, 254, 255, 1025] {
            let bytes: Vec<u8> = (0..len).map(|i| i as u8).collect();
            let r#type = base::storage::FileType::FileMp4;
            let answer = base::upload::File::File(Box::new(types::upload::File { r#type, mtime: 9, bytes })).to_bytes();
            // Cut short anywhere, too.
            for end in 0..=answer.len() {
                let read = read_file(answer[..end].to_vec()).map(|f| f.to_bytes()).ok();
                assert_eq!(
                    read,
                    base::upload::File::from_bytes(&answer[..end]).map(|f| f.to_bytes()).ok(),
                    "{len} {end}"
                );
            }
        }
        assert!(read_file(true.to_bytes()).is_err());
    }

    #[test]
    fn asks_for_aligned_chunks_that_cover_the_file() {
        const MB: i64 = 1 << 20;
        assert_eq!(chunk_count(None), None);
        assert_eq!(chunk_count(Some(0)), Some(0));
        assert_eq!(chunk_count(Some(1)), Some(1));
        assert_eq!(chunk_count(Some(MB)), Some(2));

        let size = 5 * MB / 2 + 1;
        let (count, next) = (chunk_count(Some(size)).unwrap(), AtomicI32::new(0));
        let mut requests: Vec<_> =
            std::iter::from_fn(|| take(&next, count)).map(|n| (Window::ALL.at(n), CHUNK)).collect();
        requests.sort();
        assert_eq!(requests.iter().map(|r| r.0).collect::<Vec<_>>(), (0..6).map(|n| n * MB / 2).collect::<Vec<_>>());
        for (offset, limit) in requests.iter().copied() {
            assert_eq!((offset % 4096, limit % 4096, MB % i64::from(limit)), (0, 0, 0));
            assert_eq!(offset / MB, (offset + i64::from(limit) - 1) / MB);
        }
        let last = requests.last().unwrap();
        assert!(last.0 < size && size <= last.0 + i64::from(CHUNK));
    }

    #[test]
    fn rejects_sizes_and_chunks_a_server_could_inflate() {
        assert_eq!(chunk_count(Some(i64::MAX)), None);
        assert_eq!(chunk_count(Some(-1)), None);
        let chunk = vec![0; CHUNK as usize];
        assert!(fits(0, &chunk, Some(i64::from(CHUNK)), CHUNK).is_ok());
        assert!(fits(0, &chunk, None, CHUNK).is_ok());
        assert!(fits(1, &chunk, Some(i64::from(CHUNK)), CHUNK).is_err());
        assert!(fits(0, &vec![0; CHUNK as usize + 1], None, CHUNK).is_err());
        assert!(fits(i64::from(CHUNK), b"hi", Some(3 * i64::from(CHUNK)), CHUNK).is_err());
        assert!(fits(i64::from(CHUNK), b"hi", Some(i64::from(CHUNK) + 2), CHUNK).is_ok());
    }

    #[tokio::test]
    async fn writes_chunks_at_their_offsets() {
        let sink = Sink::Memory(Mutex::new(Vec::new()));
        for (offset, chunk) in [(6, &b"gh"[..]), (0, b"abc"), (3, b"def")] {
            sink.write_at(&Window::ALL, offset, chunk.to_vec()).await.unwrap();
        }
        let Sink::Memory(out) = sink else { unreachable!() };
        assert_eq!(out.into_inner().unwrap(), b"abcdefgh");
    }

    #[tokio::test]
    async fn writes_chunks_to_a_file_at_their_offsets_whatever_their_order() {
        let dir = scratch("offsets");
        let path = dir.join("out.bin");
        let (sink, window) = (Sink::File(Arc::new(std::fs::File::create(&path).unwrap())), Window::ALL);
        // The last chunk first and all three at once, as the workers of a download write them.
        let chunks = [(6, &b"gh"[..]), (0, b"abc"), (3, b"def")];
        let writes = chunks.map(|(offset, chunk)| sink.write_at(&window, offset, chunk.to_vec()));
        assert_eq!(try_join_all(writes.into_iter()).await.unwrap(), [2, 3, 3]);
        drop(sink);
        assert_eq!(std::fs::read(&path).unwrap(), b"abcdefgh");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn memory_that_cant_be_had_is_an_error_not_an_abort() {
        let sink = Sink::Memory(Mutex::new(b"ab".to_vec()));
        // Past isize::MAX no allocator can serve it, so the reservation fails before allocating anything.
        let out_of_memory = sink.write_at(&Window::ALL, isize::MAX as u64, b"x".to_vec()).await;
        let oom = |e: &std::io::Error| e.kind() == std::io::ErrorKind::OutOfMemory;
        assert!(matches!(&out_of_memory, Err(Error::Io(e)) if oom(e)), "{out_of_memory:?}");
        let unaddressable = sink.write_at(&Window::ALL, u64::MAX, b"x".to_vec()).await;
        assert!(matches!(unaddressable, Err(Error::Unexpected(_))), "{unaddressable:?}");
        let Sink::Memory(out) = sink else { unreachable!() };
        assert_eq!(out.into_inner().unwrap(), b"ab");
    }

    #[tokio::test]
    async fn a_memory_download_holds_exactly_its_declared_size() {
        let c = CHUNK as usize;
        let (client, _rx) = Client::scripted_raw(vec![file(vec![1; c]), file(b"hi".into())]);
        let bytes = download(&client, Some(c as i64 + 2), None).await.0.unwrap();
        assert_eq!((bytes.len(), bytes.capacity()), (c + 2, c + 2));
    }

    #[tokio::test]
    async fn streams_chunks_in_file_order_whatever_order_they_arrive() {
        let c = CHUNK as usize;
        let (tx, chunks) = mpsc::channel(1);
        let download = async move {
            let sink = Sink::Stream { sent: watch::channel(0).0, chunks: tx };
            let arrive = |n: usize, len: usize, delay: usize| {
                let sink = &sink;
                async move {
                    for _ in 0..delay {
                        tokio::task::yield_now().await;
                    }
                    sink.write_at(&Window::ALL, (n * c) as u64, vec![n as u8; len]).await
                }
            };
            // Chunk 3 is short, so it ends the file and chunk 4 is dropped.
            let parts = [arrive(2, c, 0), arrive(4, c, 1), arrive(3, 7, 2), arrive(0, c, 3), arrive(1, c, 6)];
            try_join_all(parts.into_iter()).await.map(drop)
        };
        let mut stream = MediaStream { download: Some(Box::pin(download)), chunks };
        let mut got = Vec::new();
        while let Some(chunk) = stream.next().await.unwrap() {
            got.push((chunk[0], chunk.len()));
        }
        assert_eq!(got, [(0, c), (1, c), (2, c), (3, 7)]);

        let failing = Box::pin(async { Err::<(), _>(Error::Timeout) });
        let mut failed = MediaStream { download: Some(failing), chunks: mpsc::channel(1).1 };
        assert!(matches!(failed.next().await, Err(Error::Timeout)));
        assert_eq!(failed.next().await.unwrap(), None);
    }

    fn get_file(reference: &[u8], offset: i64, cdn_supported: bool) -> functions::upload::GetFile {
        let location = types::InputDocumentFileLocation {
            id: 1,
            access_hash: 2,
            file_reference: reference.to_vec(),
            thumb_size: String::new(),
        };
        let location = base::InputFileLocation::InputDocumentFileLocation(Box::new(location));
        functions::upload::GetFile { precise: false, cdn_supported, location, offset, limit: CHUNK }
    }

    fn file(bytes: Vec<u8>) -> Result<Vec<u8>> {
        let file = types::upload::File { r#type: base::storage::FileType::FilePartial, mtime: 0, bytes };
        Ok(base::upload::File::File(Box::new(file)).to_bytes())
    }

    /// [`get_file`] for a file of unknown size.
    fn get_unsized(reference: &[u8], offset: i64, cdn_supported: bool) -> functions::upload::GetFile {
        functions::upload::GetFile { limit: MAX_CHUNK, ..get_file(reference, offset, cdn_supported) }
    }

    fn error(name: &str) -> Result<Vec<u8>> {
        Err(Error::Rpc(RpcError { code: 400, name: name.into(), value: None }))
    }

    /// Message 5 in group -5, holding document 1 under reference [3].
    fn messages() -> Result<Vec<u8>> {
        let mut message = Message::bare(5, get_peer(-5), 0);
        message.media = Some(document_media("text/plain", Vec::new()));
        let messages = types::messages::Messages {
            messages: vec![base::Message::Message(Box::new(message))],
            topics: Vec::new(),
            chats: Vec::new(),
            users: Vec::new(),
        };
        Ok(base::messages::Messages::Messages(Box::new(messages)).to_bytes())
    }

    /// Downloads document 1 under reference "old"; returns the bytes or the error name, and the progress reported.
    async fn download(
        client: &Client,
        size: Option<i64>,
        source: Option<DownloadSource>,
    ) -> (Result<Vec<u8>, String>, Vec<u64>) {
        client.0.me.lock().unwrap().premium = Some(false);
        // Two workers when the size spans chunks; both use the scripted session, so nothing goes to the network.
        client.0.transfers.insert(client.dc(2).unwrap(), &client.session());
        let location = FileLocation { location: get_file(b"old", 0, true).location, dc_id: Some(2), file_size: size };
        let done = Arc::new(Mutex::new(Vec::new()));
        let log = done.clone();
        let download = DownloadMedia::new(client, Ok(location), source);
        let result = download.progress(move |d, _| log.lock().unwrap().push(d)).await.map_err(|e| match e {
            Error::Rpc(e) => e.name,
            e => e.to_string(),
        });
        let done = done.lock().unwrap().clone();
        (result, done)
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("vaegram-download-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn leftovers(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<_> =
            std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    fn to_file<'a>(client: &'a Client, location: Result<FileLocation>) -> DownloadMedia<'a> {
        client.0.me.lock().unwrap().premium = Some(false);
        DownloadMedia::new(client, location, None)
    }

    #[tokio::test]
    async fn a_bad_file_id_leaves_an_existing_file_alone() {
        let dir = scratch("bad-id");
        let path = dir.join("keep.jpg");
        std::fs::write(&path, b"old").unwrap();
        let (client, _rx) = Client::scripted_raw(Vec::new());
        let result = client.download_media("not a file id").save(&path).await;
        assert!(result.is_err());
        assert_eq!((std::fs::read(&path).unwrap(), leftovers(&dir)), (b"old".to_vec(), vec!["keep.jpg".to_string()]));
        let fresh = dir.join("sub").join("new.jpg");
        assert!(client.download_media("not a file id").save(&fresh).await.is_err());
        assert!(!dir.join("sub").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_failed_download_keeps_the_old_file() {
        let dir = scratch("failed");
        let path = dir.join("keep.bin");
        std::fs::write(&path, b"old").unwrap();
        let (client, _rx) = Client::scripted_raw(vec![error("FILE_REFERENCE_EXPIRED")]);
        client.0.transfers.insert(client.dc(2).unwrap(), &client.session());
        let location =
            FileLocation { location: get_file(b"old", 0, true).location, dc_id: Some(2), file_size: Some(2) };
        assert!(to_file(&client, Ok(location)).save(&path).await.is_err());
        assert_eq!((std::fs::read(&path).unwrap(), leftovers(&dir)), (b"old".to_vec(), vec!["keep.bin".to_string()]));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_successful_download_replaces_the_file() {
        let dir = scratch("replaced");
        let path = dir.join("out.bin");
        std::fs::write(&path, b"old").unwrap();
        let (client, _rx) = Client::scripted_raw(vec![file(b"hi".into())]);
        client.0.transfers.insert(client.dc(2).unwrap(), &client.session());
        let location =
            FileLocation { location: get_file(b"old", 0, true).location, dc_id: Some(2), file_size: Some(2) };
        to_file(&client, Ok(location)).save(&path).await.unwrap();
        assert_eq!((std::fs::read(&path).unwrap(), leftovers(&dir)), (b"hi".to_vec(), vec!["out.bin".to_string()]));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_cancelled_download_leaves_no_file() {
        let dir = scratch("cancelled");
        let path = dir.join("out.bin");
        let (session, mut requests) = Session::silent();
        let client = Client::with_session(session);
        let location =
            FileLocation { location: get_file(b"old", 0, true).location, dc_id: Some(2), file_size: Some(2) };
        let mut download = Box::pin(to_file(&client, Ok(location)).save(&path));
        // The request is out and unanswered: the download is mid-flight, with its temporary file on disk.
        tokio::select! {
            _ = &mut download => panic!("nothing answered"),
            _ = requests.recv() => {}
        }
        let names = leftovers(&dir);
        assert!(matches!(&names[..], [name] if name.starts_with("out.bin.") && name.ends_with(".part")), "{names:?}");
        drop(download);
        assert_eq!(leftovers(&dir), Vec::<String>::new());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_directory_is_not_a_destination() {
        let dir = scratch("directory");
        let (client, _rx) = Client::scripted_raw(Vec::new());
        let location =
            FileLocation { location: get_file(b"old", 0, true).location, dc_id: Some(2), file_size: Some(2) };
        assert!(matches!(to_file(&client, Ok(location)).save(&dir).await, Err(Error::InvalidArgument(_))));
        assert_eq!(leftovers(&dir), Vec::<String>::new());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn drain(rx: &mut mpsc::UnboundedReceiver<Vec<u8>>) -> Vec<Vec<u8>> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    #[cfg(feature = "websocket")]
    #[tokio::test]
    async fn websocket_turns_off_cdn() {
        let (mut client, mut rx) = Client::scripted_raw(vec![file(b"hi".into())]);
        Arc::get_mut(&mut client.0).unwrap().options.websocket = true;
        let (result, _) = download(&client, Some(2), None).await;
        assert_eq!((result, drain(&mut rx)), (Ok(b"hi".to_vec()), vec![get_file(b"old", 0, false).to_bytes()]));
    }

    #[tokio::test]
    async fn refetches_the_message_once_for_an_expired_reference() {
        let get_messages = functions::messages::GetMessages::CONSTRUCTOR_ID.to_le_bytes();
        let (old, fresh) = (get_file(b"old", 0, true).to_bytes(), get_file(&[3], 0, true).to_bytes());
        let expired = || Err("FILE_REFERENCE_EXPIRED".into());
        let source = Some(DownloadSource::Message(-5, 5));

        let (client, mut rx) =
            Client::scripted_raw(vec![error("FILE_REFERENCE_EXPIRED"), messages(), file(b"hi".into())]);
        let (result, _) = download(&client, Some(2), source).await;
        let sent = drain(&mut rx);
        assert_eq!((result, [&sent[0], &sent[2]]), (Ok(b"hi".to_vec()), [&old, &fresh]));
        assert_eq!(sent[1][..4], get_messages);

        let replies = vec![error("FILE_REFERENCE_EXPIRED"), messages(), error("FILE_REFERENCE_EXPIRED")];
        let (client, mut rx) = Client::scripted_raw(replies);
        assert_eq!((download(&client, Some(5), source).await.0, drain(&mut rx).len()), (expired(), 3));
        let (client, mut rx) = Client::scripted_raw(vec![error("FILE_REFERENCE_EXPIRED")]);
        assert_eq!((download(&client, Some(5), None).await.0, drain(&mut rx)), (expired(), vec![old]));
    }

    /// Story 7, holding document 1 under reference [3].
    fn story_item() -> types::StoryItem {
        types::StoryItem {
            pinned: false,
            public: false,
            close_friends: false,
            min: false,
            noforwards: false,
            edited: false,
            contacts: false,
            selected_contacts: false,
            out: false,
            id: 7,
            date: 0,
            from_id: None,
            fwd_from: None,
            expire_date: 0,
            caption: None,
            entities: None,
            media: document_media("text/plain", Vec::new()),
            media_areas: None,
            privacy: None,
            views: None,
            sent_reaction: None,
            albums: None,
            music: None,
        }
    }

    fn stories() -> Result<Vec<u8>> {
        let stories = types::stories::Stories {
            count: 1,
            stories: vec![base::StoryItem::StoryItem(Box::new(story_item()))],
            pinned_to_top: None,
            chats: Vec::new(),
            users: Vec::new(),
        };
        Ok(base::stories::Stories::Stories(Box::new(stories)).to_bytes())
    }

    #[tokio::test]
    async fn refetches_the_story_once_for_an_expired_reference() {
        let (old, fresh) = (get_file(b"old", 0, true).to_bytes(), get_file(&[3], 0, true).to_bytes());
        let (client, mut rx) =
            Client::scripted_raw(vec![error("FILE_REFERENCE_EXPIRED"), stories(), file(b"hi".into())]);
        let (result, _) = download(&client, Some(2), Some(DownloadSource::Story(-5, 7))).await;
        let sent = drain(&mut rx);
        assert_eq!((result, [&sent[0], &sent[2]]), (Ok(b"hi".to_vec()), [&old, &fresh]));
        let peer = base::InputPeer::InputPeerChat(types::InputPeerChat { chat_id: 5 });
        assert_eq!(sent[1], functions::stories::GetStoriesByID { peer, id: vec![7] }.to_bytes());
    }

    #[tokio::test]
    async fn a_story_download_renews_through_the_story() {
        let (client, mut rx) =
            Client::scripted_raw(vec![error("FILE_REFERENCE_EXPIRED"), stories(), file(b"hello".into())]);
        client.0.me.lock().unwrap().premium = Some(false);
        let item = base::StoryItem::StoryItem(Box::new(story_item()));
        let story = Story::parse(&client, &get_peer(-5), item, &Entities::default()).unwrap();
        assert_eq!(story.download().await.unwrap(), b"hello");
        let peer = base::InputPeer::InputPeerChat(types::InputPeerChat { chat_id: 5 });
        assert_eq!(drain(&mut rx)[1], functions::stories::GetStoriesByID { peer, id: vec![7] }.to_bytes());
    }

    #[tokio::test]
    async fn renews_a_reference_that_expires_mid_file() {
        let c = MAX_CHUNK as usize;
        let replies = vec![file(vec![1; c]), error("FILE_REFERENCE_EXPIRED"), messages(), file(b"hi".into())];
        let (client, mut rx) = Client::scripted_raw(replies);
        let (result, done) = download(&client, None, Some(DownloadSource::Message(-5, 5))).await;
        let sent = drain(&mut rx);
        let expected = [vec![1; c], b"hi".to_vec()].concat();
        assert_eq!((result, done), (Ok(expected), vec![c as u64, c as u64 + 2]));
        let (old, fresh) =
            (get_unsized(b"old", i64::from(MAX_CHUNK), false), get_unsized(&[3], i64::from(MAX_CHUNK), false));
        assert_eq!((sent.len(), &sent[1], &sent[3]), (4, &old.to_bytes(), &fresh.to_bytes()));
    }

    #[tokio::test]
    async fn workers_hitting_the_same_expiry_renew_it_once() {
        let (c, expired) = (CHUNK as usize, || error("FILE_REFERENCE_EXPIRED"));
        let replies = vec![expired(), expired(), messages(), file(vec![1; c]), file(b"hi".into())];
        let (client, mut rx) = Client::scripted_raw(replies);
        let (result, _) = download(&client, Some(c as i64 + 2), Some(DownloadSource::Message(-5, 5))).await;
        assert_eq!(result, Ok([vec![1; c], b"hi".to_vec()].concat()));
        let get_messages = functions::messages::GetMessages::CONSTRUCTOR_ID.to_le_bytes();
        let sent = drain(&mut rx);
        let renewals = sent.iter().filter(|b| b[..4] == get_messages).count();
        assert_eq!((renewals, sent.len()), (1, 5));
    }

    #[tokio::test]
    async fn workers_told_the_file_moved_follow_it_together() {
        let c = CHUNK as usize;
        let moved = || Err(Error::Rpc(RpcError::parse(303, "FILE_MIGRATE_4")));
        let (client, mut rx) = Client::scripted_raw(vec![moved(), moved()]);
        let (there, mut there_rx) = Session::scripted(vec![file(vec![1; c]), file(b"hi".into())]);
        (0..2).for_each(|_| client.0.transfers.insert(client.dc(4).unwrap(), &there));
        let (result, done) = download(&client, Some(c as i64 + 2), None).await;
        assert_eq!(result, Ok([vec![1; c], b"hi".to_vec()].concat()));
        assert_eq!((done.len(), drain(&mut rx).len(), drain(&mut there_rx).len()), (2, 2, 2));
    }

    #[tokio::test]
    async fn a_dc_that_lost_the_key_gets_a_new_one_and_the_login_again() {
        let dc = TestDc::start([5; 256], false).await;
        let client = dc.client([5; 256]).await;
        // What a request gets when the server no longer knows the connection's key, and then every later one would.
        let (stale, _stale_rx) = Session::scripted(vec![Err(Error::Transport(404))]);
        client.0.transfers.insert(client.dc(4).unwrap(), &stale);
        let location = FileLocation { dc_id: Some(4), ..location(Some(2)) };
        let e = to_file(&client, Ok(location)).await.unwrap_err();
        // The test DC has no files, so its own refusal shows the chunk got to it, under a key made just now.
        assert!(matches!(&e, Error::Rpc(e) if e.is("NOT_IN_THE_TEST_DC")), "{e:?}");
        assert_eq!(dc.handshakes(), [(2, 4, false)]);
        let imports = dc.seen().into_iter().filter(|s| s.ids.contains(&IMPORT_AUTHORIZATION)).map(|s| s.connection);
        assert_eq!(imports.collect::<Vec<_>>(), [2]);
    }

    /// Chunk 0 comes from the CDN, chunk 1 gets `second` from it and `master` from the master DC if it falls back;
    /// `next_hashes` answers the CDN check's question about a hash after a short part. Returns the requests the master
    /// DC and the CDN got.
    async fn via_cdn(
        second: Result<Vec<u8>>,
        next_hashes: Option<Vec<base::FileHash>>,
        master: Vec<u8>,
        size: Option<i64>,
    ) -> (Vec<Vec<u8>>, usize) {
        let limit = if size.is_some() { CHUNK } else { MAX_CHUNK };
        let (key, iv) = ([1u8; 32], [2u8; 16]);
        let plain: Vec<u8> = (0..limit).map(|i| (i * 7) as u8).collect();
        let (mut cipher, mut counter) = (plain.clone(), iv);
        counter[12..].fill(0);
        aes::ctr256(&mut cipher, &key, &mut counter, &mut 0);
        let hash = types::FileHash { offset: 0, limit, hash: sha256(&[&plain]).to_vec() };
        let redirect = types::upload::FileCdnRedirect {
            dc_id: 203,
            file_token: b"token".to_vec(),
            encryption_key: key.to_vec(),
            encryption_iv: iv.to_vec(),
            file_hashes: vec![base::FileHash::FileHash(Box::new(hash))],
        };
        let redirect = Ok(base::upload::File::FileCdnRedirect(Box::new(redirect)).to_bytes());
        let part = base::upload::CdnFile::CdnFile(Box::new(types::upload::CdnFile { bytes: cipher }));
        let (cdn, mut cdn_rx) = Session::scripted(vec![Ok(part.to_bytes()), second]);

        let mut replies = vec![redirect];
        replies.extend(next_hashes.map(|h| Ok(h.to_bytes())));
        replies.push(file(master.clone()));
        let (client, mut rx) = Client::scripted_raw(replies);
        client.serve_cdn(203, &cdn);
        client.0.transfers.insert(client.dc(203).unwrap(), &cdn);
        // As a stream, whose first chunk goes alone, so the next one goes to the CDN with a size too.
        let mut stream = client.download_media(located(&client, size)).stream();
        let mut got = Vec::new();
        while let Some(chunk) = stream.next().await.unwrap() {
            got.extend(chunk);
        }
        assert_eq!(got, [plain, master].concat());
        (drain(&mut rx), drain(&mut cdn_rx).len())
    }

    #[tokio::test]
    async fn chunks_beside_the_first_come_from_the_master_dc_until_the_cdn_serves_one() {
        let c = CHUNK as usize;
        let redirect = types::upload::FileCdnRedirect {
            dc_id: 203,
            file_token: b"token".to_vec(),
            encryption_key: vec![1; 32],
            encryption_iv: vec![2; 16],
            file_hashes: Vec::new(),
        };
        let redirect = Ok(base::upload::File::FileCdnRedirect(Box::new(redirect)).to_bytes());
        // The CDN refuses the first chunk, so the master DC serves that one too, after the second.
        let (cdn, mut cdn_rx) = Session::scripted(vec![error("FILE_TOKEN_INVALID")]);
        let (client, mut rx) = Client::scripted_raw(vec![redirect, file(b"hi".into()), file(vec![1; c])]);
        client.serve_cdn(203, &cdn);
        client.0.transfers.insert(client.dc(203).unwrap(), &cdn);
        let (result, _) = download(&client, Some(c as i64 + 2), None).await;
        assert_eq!(result, Ok([vec![1; c], b"hi".to_vec()].concat()));
        let at = i64::from(CHUNK);
        let asked = [(0, true), (at, false), (0, false)].map(|(at, cdn)| get_file(b"old", at, cdn).to_bytes());
        assert_eq!((drain(&mut rx), drain(&mut cdn_rx).len()), (asked.to_vec(), 1));
    }

    #[tokio::test]
    async fn the_master_dc_serves_the_rest_once_the_cdn_fails() {
        let (sent, cdn_sent) = via_cdn(error("FILE_TOKEN_INVALID"), None, b"hi".to_vec(), None).await;
        let master =
            [get_unsized(b"old", 0, true).to_bytes(), get_unsized(b"old", i64::from(MAX_CHUNK), false).to_bytes()];
        assert_eq!((sent, cdn_sent), (master.to_vec(), 2));
    }

    #[tokio::test]
    async fn the_master_dc_serves_a_chunk_the_cdn_cut_short() {
        let c = CHUNK as usize;
        let empty = base::upload::CdnFile::CdnFile(Box::new(types::upload::CdnFile { bytes: Vec::new() })).to_bytes();
        let more = |offset: i32| {
            let hash = types::FileHash { offset: offset.into(), limit: 2, hash: vec![0; 32] };
            Some(vec![base::FileHash::FileHash(Box::new(hash))])
        };
        // Without a size only the master's hash after the cut shows the file goes on.
        for (master, size, cut) in [(vec![9; c], Some(2 * c as i64), CHUNK), (b"hi".to_vec(), None, MAX_CHUNK)] {
            let (sent, cdn_sent) = via_cdn(Ok(empty.clone()), more(cut), master, size).await;
            assert_eq!((sent.len(), cdn_sent), (3, 2));
        }
    }

    #[tokio::test]
    async fn a_short_chunk_before_the_known_end_is_an_error() {
        let c = CHUNK as usize;
        let short = |result: Result<Vec<u8>, String>| result.is_err_and(|e| e.contains("doesn't match the file size"));
        let (client, _rx) = Client::scripted_raw(vec![file(vec![1; c]), file(b"hi".into())]);
        assert!(short(download(&client, Some(2 * c as i64), None).await.0));
        let (client, _rx) = Client::scripted_raw(vec![file(b"hi".into())]);
        assert!(short(download(&client, Some(5), None).await.0));
    }

    #[tokio::test]
    async fn a_takeout_download_wraps_every_chunk_and_skips_the_cdn() {
        let c = MAX_CHUNK as usize;
        let (client, mut rx) = Client::scripted_raw(vec![file(vec![1; c]), file(b"hi".into())]);
        let takeout = Client(client.0.clone(), Some(7));
        let (result, _) = download(&takeout, None, None).await;
        assert_eq!(result, Ok([vec![1; c], b"hi".to_vec()].concat()));
        let wrapped =
            |offset| functions::InvokeWithTakeout { takeout_id: 7, query: get_unsized(b"old", offset, false) };
        assert_eq!(drain(&mut rx), [wrapped(0).to_bytes(), wrapped(i64::from(MAX_CHUNK)).to_bytes()]);
    }

    /// `n` chunks whose bytes differ from one offset to the next.
    fn numbered(n: usize) -> Vec<u8> {
        (0..n * CHUNK as usize).map(|i| (i % 251) as u8).collect()
    }

    fn location(size: Option<i64>) -> FileLocation {
        FileLocation { location: get_file(b"old", 0, true).location, dc_id: Some(2), file_size: size }
    }

    fn located(client: &Client, size: Option<i64>) -> FileLocation {
        client.0.me.lock().unwrap().premium = Some(false);
        client.0.transfers.insert(client.dc(2).unwrap(), &client.session());
        location(size)
    }

    /// The bytes or the error, and each `(done, total)` reported.
    type Ranged = (Result<Vec<u8>, String>, Vec<(u64, u64)>);

    /// Bytes `offset..offset + limit` of document 1, to the end without a limit.
    async fn ranged(
        client: &Client,
        size: Option<i64>,
        offset: u64,
        limit: Option<u64>,
        source: Option<DownloadSource>,
    ) -> Ranged {
        let mut download = DownloadMedia::new(client, Ok(located(client, size)), source).offset(offset);
        if let Some(limit) = limit {
            download = download.limit(limit);
        }
        let done = Arc::new(Mutex::new(Vec::new()));
        let log = done.clone();
        let result = download.progress(move |d, t| log.lock().unwrap().push((d, t))).await.map_err(|e| e.to_string());
        let done = done.lock().unwrap().clone();
        (result, done)
    }

    /// Bytes CHUNK + 10 .. 2 * CHUNK + 10 of a three-chunk file.
    async fn middle_of_three() -> (Ranged, Vec<Vec<u8>>, Vec<u8>) {
        let (c, whole) = (CHUNK as usize, numbered(3));
        let (client, mut rx) =
            Client::scripted_raw(vec![file(whole[c..2 * c].to_vec()), file(whole[2 * c..].to_vec())]);
        let got = ranged(&client, Some(3 * c as i64), c as u64 + 10, Some(c as u64), None).await;
        (got, drain(&mut rx), whole)
    }

    #[tokio::test]
    async fn a_range_asks_only_for_the_chunks_it_covers() {
        let c = CHUNK as usize;
        let ((result, _), sent, whole) = middle_of_three().await;
        assert_eq!(result, Ok(whole[c + 10..2 * c + 10].to_vec()));
        let at = i64::from(CHUNK);
        assert_eq!(sent, [get_file(b"old", at, true).to_bytes(), get_file(b"old", 2 * at, false).to_bytes()]);
    }

    #[tokio::test]
    async fn progress_counts_only_the_range() {
        let c = CHUNK as u64;
        let ((_, done), _, _) = middle_of_three().await;
        assert_eq!(done, [(c - 10, c), (c, c)]);
    }

    #[tokio::test]
    async fn a_range_stream_yields_only_the_range_in_order() {
        let (c, whole) = (CHUNK as usize, numbered(3));
        let (client, _rx) = Client::scripted_raw(vec![file(whole[c..2 * c].to_vec()), file(whole[2 * c..].to_vec())]);
        let mut stream = client.download_media(located(&client, Some(3 * c as i64))).offset(c as u64 + 10).stream();
        let mut got = Vec::new();
        while let Some(piece) = stream.next().await.unwrap() {
            got.push(piece);
        }
        assert_eq!(got, [whole[c + 10..2 * c].to_vec(), whole[2 * c..].to_vec()]);
    }

    #[tokio::test]
    async fn a_short_range_asks_for_little_more_than_itself() {
        let (whole, size) = (numbered(4), 4 * i64::from(CHUNK));
        // Where the range starts and its length, then the one request's offset and limit.
        for (size, start, len, offset, limit) in [
            (Some(size), 5, 10, 0, 1024),
            (Some(size), 3000, 65_536, 2048, 66_560),
            // Over the edge between two chunks of 512 KiB, in one block of 1 MiB.
            (Some(size), 524_000, 1000, 523_264, 2048),
            (Some(size), 2_097_000, 152, 2_096_128, 1024),
            (None, 1_048_576, 1024, 1_048_576, 1024),
        ] {
            let (from, to) = (offset as usize, offset as usize + limit as usize);
            let (client, mut rx) = Client::scripted_raw(vec![file(whole[from..to].to_vec())]);
            let (result, _) = ranged(&client, size, start, Some(len), None).await;
            assert_eq!(result, Ok(whole[start as usize..(start + len) as usize].to_vec()), "{start} {len}");
            let request = functions::upload::GetFile { precise: true, limit, ..get_file(b"old", offset, false) };
            assert_eq!(drain(&mut rx), [request.to_bytes()], "{start} {len}");
        }
    }

    #[test]
    fn a_range_is_precise_only_when_that_fetches_less_within_one_block() {
        let window = |start, len, size: Option<i64>| {
            let window = Window::new(start, len, size.map(|s| s as u64)).unwrap().fitted(size);
            (window.precise, window.first_offset(), window.bound - window.first, window.chunk)
        };
        let c = i64::from(CHUNK);
        // A whole small file, the end of a file, a range over a 1 MiB edge, one of a chunk or more.
        assert_eq!(window(0, None, Some(10)), (false, 0, 1, CHUNK));
        assert_eq!(window(3 * c as u64, None, Some(3 * c + 10)), (false, 3 * c, 1, CHUNK));
        assert_eq!(window(2 * c as u64 - 1, Some(2), Some(9 * c)), (false, c, 2, CHUNK));
        assert_eq!(window(10, Some(c as u64), Some(9 * c)), (false, 0, 2, CHUNK));
        assert_eq!(window(1024, Some(c as u64), Some(9 * c)), (true, 1024, 1, CHUNK));
        // Without a size, parts of 1 MiB only where fewer of them do: not for one of 512 KiB, nor two halves.
        assert_eq!(window(c as u64, Some(c as u64), None), (false, c, 1, CHUNK));
        assert_eq!(window(2 * c as u64 - 32_768, Some(65_536), None), (false, c, 2, CHUNK));
        assert_eq!(window(c as u64, Some(2 * c as u64), None), (false, c, 2, CHUNK));
        assert_eq!(window(0, Some(2 * c as u64), None), (false, 0, 1, MAX_CHUNK));
        assert_eq!(window(0, None, None).3, MAX_CHUNK);
        assert_eq!(window(0, Some(i64::MAX as u64), None).3, MAX_CHUNK);
        assert_eq!(window(u64::from(u32::MAX), Some(u64::MAX), None).3, MAX_CHUNK);
    }

    #[tokio::test]
    async fn a_range_stream_shorter_than_a_chunk_ends_with_it() {
        let whole = numbered(1);
        let (client, _rx) = Client::scripted_raw(vec![file(whole[1024..3072].to_vec())]);
        let mut stream =
            client.download_media(located(&client, Some(3 * i64::from(CHUNK)))).offset(1500).limit(1000).stream();
        assert_eq!(stream.next().await.unwrap(), Some(whole[1500..2500].to_vec()));
        assert_eq!(stream.next().await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_range_to_a_file_starts_at_the_files_start() {
        let whole = numbered(1);
        let (client, _rx) = Client::scripted_raw(vec![file(whole[..1024].to_vec())]);
        let location = located(&client, Some(2 * i64::from(CHUNK)));
        let path = std::env::temp_dir().join(format!("vaegram-range-{}.bin", std::process::id()));
        client.download_media(location).offset(5).limit(10).save(&path).await.unwrap();
        let written = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(written, whole[5..15]);
    }

    #[tokio::test]
    async fn an_offset_past_the_known_end_sends_nothing() {
        let (client, mut rx) = Client::recording_raw();
        assert_eq!(client.download_media(location(Some(5))).offset(5).await.unwrap(), b"");
        assert_eq!(client.download_media(location(Some(5))).offset(9).stream().next().await.unwrap(), None);
        // No file Telegram stores reaches this chunk, whatever size it gives.
        assert_eq!(client.download_media(location(None)).offset(u64::MAX).await.unwrap(), b"");
        assert!(drain(&mut rx).is_empty());
    }

    #[tokio::test]
    async fn limit_zero_sends_nothing() {
        let (client, mut rx) = Client::recording_raw();
        assert_eq!(client.download_media(location(None)).limit(0).await.unwrap(), b"");
        assert_eq!(client.download_media(location(Some(5))).offset(2).limit(0).await.unwrap(), b"");
        assert!(drain(&mut rx).is_empty());
    }

    #[tokio::test]
    async fn an_open_range_without_a_size_ends_at_the_short_chunk() {
        let (c, at) = (MAX_CHUNK as usize, i64::from(MAX_CHUNK));
        let (client, mut rx) = Client::scripted_raw(vec![file(vec![1; c]), file(b"hi".into())]);
        let (result, _) = ranged(&client, None, c as u64 + 3, None, None).await;
        assert_eq!(result, Ok([vec![1; c - 3], b"hi".to_vec()].concat()));
        assert_eq!(
            drain(&mut rx),
            [get_unsized(b"old", at, true).to_bytes(), get_unsized(b"old", 2 * at, false).to_bytes()]
        );
    }

    #[tokio::test]
    async fn a_ranged_takeout_download_wraps_every_chunk_and_skips_the_cdn() {
        let c = MAX_CHUNK as usize;
        let (client, mut rx) = Client::scripted_raw(vec![file(vec![1; c]), file(b"hi".into())]);
        let takeout = Client(client.0.clone(), Some(7));
        let (result, _) = ranged(&takeout, None, c as u64 + 1, None, None).await;
        assert_eq!(result, Ok([vec![1; c - 1], b"hi".to_vec()].concat()));
        let wrapped =
            |offset| functions::InvokeWithTakeout { takeout_id: 7, query: get_unsized(b"old", offset, false) };
        let at = i64::from(MAX_CHUNK);
        assert_eq!(drain(&mut rx), [wrapped(at).to_bytes(), wrapped(2 * at).to_bytes()]);
    }

    #[tokio::test]
    async fn a_ranged_download_renews_an_expired_reference() {
        let at = i64::from(MAX_CHUNK);
        let replies = vec![error("FILE_REFERENCE_EXPIRED"), messages(), file(b"hello".into())];
        let (client, mut rx) = Client::scripted_raw(replies);
        let (result, _) = ranged(&client, None, at as u64 + 1, None, Some(DownloadSource::Message(-5, 5))).await;
        assert_eq!(result, Ok(b"ello".to_vec()));
        let sent = drain(&mut rx);
        let (old, fresh) = (get_unsized(b"old", at, true).to_bytes(), get_unsized(&[3], at, true).to_bytes());
        assert_eq!((sent.len(), &sent[0], &sent[2]), (3, &old, &fresh));
    }

    #[tokio::test]
    async fn a_cdn_range_fetches_the_missing_hashes() {
        let at = i64::from(CHUNK);
        let (key, iv) = ([1u8; 32], [2u8; 16]);
        let plain: Vec<u8> = (0..100).map(|i| (i * 7) as u8).collect();
        let (mut cipher, mut counter) = (plain.clone(), iv);
        counter[12..].copy_from_slice(&((at / 16) as u32).to_be_bytes());
        aes::ctr256(&mut cipher, &key, &mut counter, &mut 0);
        let hash = |offset, bytes: &[u8]| {
            let hash = types::FileHash { offset, limit: bytes.len() as i32, hash: sha256(&[bytes]).to_vec() };
            base::FileHash::FileHash(Box::new(hash))
        };
        // The redirect only covers the start of the file.
        let redirect = types::upload::FileCdnRedirect {
            dc_id: 203,
            file_token: b"token".to_vec(),
            encryption_key: key.to_vec(),
            encryption_iv: iv.to_vec(),
            file_hashes: vec![hash(0, &[0; 16])],
        };
        let redirect = Ok(base::upload::File::FileCdnRedirect(Box::new(redirect)).to_bytes());
        let part = base::upload::CdnFile::CdnFile(Box::new(types::upload::CdnFile { bytes: cipher }));
        let (cdn, mut cdn_rx) = Session::scripted(vec![Ok(part.to_bytes())]);
        let none: Vec<base::FileHash> = Vec::new();
        let replies = vec![redirect, Ok(vec![hash(at, &plain)].to_bytes()), Ok(none.to_bytes())];
        let (client, mut rx) = Client::scripted_raw(replies);
        client.serve_cdn(203, &cdn);
        client.0.transfers.insert(client.dc(203).unwrap(), &cdn);

        let (result, _) = ranged(&client, Some(at + 100), at as u64 + 3, None, None).await;
        assert_eq!(result, Ok(plain[3..].to_vec()));
        let hashes = |offset| functions::upload::GetCdnFileHashes { file_token: b"token".to_vec(), offset }.to_bytes();
        assert_eq!(drain(&mut rx), [get_file(b"old", at, true).to_bytes(), hashes(at), hashes(at + 100)]);
        assert_eq!(drain(&mut cdn_rx).len(), 1);
    }

    fn one_download_at_a_time(client: &mut Client) {
        Arc::get_mut(&mut client.0).unwrap().transmissions = Some(Transmissions::new(1));
    }

    #[tokio::test]
    async fn a_second_download_waits_for_the_first() {
        let (mut client, mut rx) = Client::scripted_raw(vec![file(b"hi".to_vec())]);
        one_download_at_a_time(&mut client);
        let location = located(&client, Some(2));
        let held = client.download_slot().await;
        let second = tokio::spawn({
            let client = client.clone();
            async move { client.download_media(location).await }
        });
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert!(!second.is_finished(), "the download ran without a slot");
        assert!(drain(&mut rx).is_empty());
        drop(held);
        assert_eq!(second.await.unwrap().unwrap(), b"hi");
    }

    #[tokio::test]
    async fn an_empty_window_takes_no_permit() {
        let (mut client, mut rx) = Client::recording_raw();
        one_download_at_a_time(&mut client);
        let _held = client.download_slot().await;
        let empty = client.download_media(location(Some(5))).offset(5).await;
        assert_eq!(empty.unwrap(), b"");
        assert!(drain(&mut rx).is_empty());
    }

    #[tokio::test]
    async fn a_dropped_stream_frees_its_permit() {
        // Two chunks, so the download uses two connections: the client's own session, registered twice (by
        // `with_session` and `located`). A third chunk would make it ask for a third connection, and the pool would
        // dial the real data center, so the test would pass or fail with the network.
        let (c, whole) = (CHUNK as usize, numbered(2));
        let replies = (0..2).map(|i| file(whole[i * c..(i + 1) * c].to_vec())).collect();
        let (mut client, _rx) = Client::scripted_raw(replies);
        one_download_at_a_time(&mut client);
        let slots = client.0.transmissions.as_ref().unwrap().downloads.clone();
        let mut stream = client.download_media(located(&client, Some(2 * c as i64))).stream();
        assert!(stream.next().await.unwrap().is_some());
        assert_eq!(slots.available_permits(), 0, "the stream isn't done, so it keeps its slot");
        drop(stream);
        assert_eq!(slots.available_permits(), 1);
    }

    /// A chunk's time at a bot's download pace of 28 MiB/s within a quota window: 18 ms.
    fn chunk_time() -> Duration {
        Duration::from_nanos(CHUNK as u64 * 1_000_000_000 / (28 << 20))
    }

    /// Document 1, `size` bytes on DC `dc_id`.
    fn document(dc_id: i32, size: usize) -> FileLocation {
        FileLocation { location: get_file(b"old", 0, true).location, dc_id: Some(dc_id), file_size: Some(size as i64) }
    }

    /// [`document`], with 8 connections to DC `dc_id`: the client's session each time, so they share one gate.
    fn on_eight(client: &Client, dc_id: i32, size: usize) -> FileLocation {
        for _ in 0..8 {
            client.0.transfers.insert(client.dc(dc_id).unwrap(), &client.session());
        }
        document(dc_id, size)
    }

    type Log = mpsc::UnboundedReceiver<(Instant, usize)>;

    /// `n` connections to DC 2 in `client`'s pool, each answering with a full chunk a second after it's asked.
    fn slow_dc(client: &Client, n: usize) -> Vec<(Session, Log)> {
        slow_dc_answering(client, n, || file(vec![1; CHUNK as usize]))
    }

    /// [`slow_dc`], answering with `reply()`.
    fn slow_dc_answering(client: &Client, n: usize, reply: fn() -> Result<Vec<u8>>) -> Vec<(Session, Log)> {
        let slow = || {
            let (session, log) = Session::slow(Duration::from_secs(1), reply);
            client.0.transfers.insert(client.dc(2).unwrap(), &session);
            (session, log)
        };
        (0..n).map(|_| slow()).collect()
    }

    /// Every request the connections took, by when it came: which connection, how long after `start`, and how many
    /// that connection had unanswered then, that one included.
    fn requests(dc: &mut [(Session, Log)], start: Instant) -> Vec<(usize, Duration, usize)> {
        let mut requests = Vec::new();
        for (i, (_, log)) in dc.iter_mut().enumerate() {
            while let Ok((at, unanswered)) = log.try_recv() {
                requests.push((i, at - start, unanswered));
            }
        }
        requests.sort_by_key(|&(i, at, _)| (at, i));
        requests
    }

    fn as_user(client: &Client) {
        let mut me = client.0.me.lock().unwrap();
        (me.is_bot, me.premium) = (false, Some(false));
    }

    /// How long after `start` each of the first `n` requests reached the session behind `rx`.
    async fn sent_after(rx: &mut mpsc::UnboundedReceiver<Vec<u8>>, start: Instant, n: usize) -> Vec<Duration> {
        let mut after = Vec::new();
        while after.len() < n && rx.recv().await.is_some() {
            after.push(start.elapsed());
        }
        after
    }

    /// Asserts the k-th request went in its turn, k chunks' time in, give or take the timer's millisecond.
    fn in_turn(after: &[Duration]) {
        for (k, at) in after.iter().enumerate() {
            let turn = chunk_time() * k as u32;
            assert!(turn <= *at && *at <= turn + Duration::from_millis(1), "request {k} went at {at:?}, not {turn:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_bots_chunks_go_one_at_a_time_at_its_pace() {
        let c = CHUNK as usize;
        let (client, mut rx) = Client::scripted_raw((0..16).map(|_| file(vec![1; c])).collect());
        let (start, location) = (Instant::now(), on_eight(&client, 2, 16 * c));
        let download = async { client.download_media(location).await };
        let (bytes, after) = tokio::join!(download, sent_after(&mut rx, start, 16));
        assert_eq!(bytes.unwrap().len(), 16 * c);
        in_turn(&after);
    }

    #[tokio::test(start_paused = true)]
    async fn a_bot_keeps_one_chunk_in_flight_on_each_of_8_connections_from_8_mib() {
        let (client, c) = (Client::offline(), CHUNK as usize);
        let mut dc = slow_dc(&client, 8);
        let start = Instant::now();
        assert_eq!(client.download_media(document(2, 16 * c)).await.unwrap().len(), 16 * c);
        let requests = requests(&mut dc, start);
        assert!(requests.iter().all(|r| r.2 == 1), "{requests:?}");
        // One on each connection in turn, from the start.
        assert_eq!(requests.len(), 16);
        in_turn(&requests[..8].iter().map(|r| r.1).collect::<Vec<_>>());
        assert_eq!(requests[..8].iter().map(|r| r.0).collect::<HashSet<_>>().len(), 8);
    }

    #[tokio::test(start_paused = true)]
    async fn a_large_download_goes_on_beside_a_stream_nobody_reads() {
        let (client, c) = (Client::offline(), CHUNK as usize);
        let _dc = slow_dc(&client, 8);
        // Its reader takes the first chunk and stops, as a paused player does, with a getFile out on each of the 8
        // connections the other download needs too.
        let mut stream = client.download_media(document(2, 32 * c)).stream();
        assert!(stream.next().await.unwrap().is_some());
        let other = async { client.download_media(document(2, 16 * c)).await };
        let other = tokio::time::timeout(Duration::from_secs(60), other).await.expect("waits for the stream's reader");
        assert_eq!(other.unwrap().len(), 16 * c);
        assert!(stream.next().await.unwrap().is_some());
    }

    // A user account's parts wait for the quota with no gate, and nobody polls the download while the reader is away.
    #[tokio::test(start_paused = true)]
    async fn a_user_accounts_paused_stream_holds_no_other_large_download_back() {
        let (client, c) = (Client::offline(), CHUNK as usize);
        as_user(&client);
        let _dc = slow_dc(&client, 4);
        let mut stream = client.download_media(document(2, 32 * c)).stream();
        assert!(stream.next().await.unwrap().is_some());
        let other = async { client.download_media(document(2, 16 * c)).await };
        let other = tokio::time::timeout(Duration::from_secs(60), other).await.expect("waits for the stream's reader");
        assert_eq!(other.unwrap().len(), 16 * c);
        assert!(stream.next().await.unwrap().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_streams_first_chunk_goes_alone() {
        let (client, c) = (Client::offline(), CHUNK as usize);
        as_user(&client);
        let mut dc = slow_dc(&client, 4);
        let start = Instant::now();
        let mut stream = client.download_media(document(2, 3 * c)).stream();
        while stream.next().await.unwrap().is_some() {}
        let (zero, second) = (Duration::ZERO, Duration::from_secs(1));
        assert_eq!(requests(&mut dc, start).iter().map(|r| r.1).collect::<Vec<_>>(), [zero, second, second]);
    }

    #[tokio::test]
    async fn a_file_of_a_few_chunks_or_of_unknown_size_goes_without_looking_premium_up() {
        for (size, request) in [(Some(2), get_file(b"old", 0, true)), (None, get_unsized(b"old", 0, true))] {
            let (client, mut rx) = Client::scripted_raw(vec![file(b"hi".into())]);
            let location = located(&client, size);
            {
                let mut me = client.0.me.lock().unwrap();
                (me.is_bot, me.premium) = (false, None);
            }
            assert_eq!(client.download_media(location).await.unwrap(), b"hi");
            assert_eq!(drain(&mut rx), [request.to_bytes()]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_user_account_keeps_2_chunks_in_flight_on_each_of_4_connections_unpaced() {
        let (client, c) = (Client::offline(), CHUNK as usize);
        as_user(&client);
        let mut dc = slow_dc(&client, 8);
        let start = Instant::now();
        // Under 8 MiB, so unpaced.
        assert_eq!(client.download_media(document(2, 15 * c)).await.unwrap().len(), 15 * c);
        let requests = requests(&mut dc, start);
        // 8 at once from the start, and 7 more when those are in, a second later.
        let at: Vec<_> = requests.iter().map(|r| r.1).collect();
        assert_eq!(at, [[Duration::ZERO; 8].as_slice(), &[Duration::from_secs(1); 7]].concat());
        // No connection ever has a third chunk asked for, so 8 on 4 connections are 2 on each.
        assert_eq!(requests.iter().map(|r| r.2).max(), Some(2), "{requests:?}");
        assert_eq!(requests.iter().map(|r| r.0).collect::<HashSet<_>>().len(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn a_bots_download_under_8_mib_goes_ungated_on_4_connections_with_one_chunk_on_each() {
        let c = CHUNK as usize;
        // A bot keeps one chunk in flight on each connection, a user account two.
        for (bot, last) in [(true, 1), (false, 0)] {
            let client = Client::offline();
            if !bot {
                as_user(&client);
            }
            let mut dc = slow_dc(&client, 8);
            let start = Instant::now();
            assert_eq!(client.download_media(document(2, 6 * c)).await.unwrap().len(), 6 * c);
            let requests = requests(&mut dc, start);
            // 4 at once on 4 connections. The last two go with them on a user account, and when two of those are in
            // on a bot.
            let last = Duration::from_secs(last);
            let at: Vec<_> = requests.iter().map(|r| r.1).collect();
            assert_eq!(at, [[Duration::ZERO; 4].as_slice(), &[last; 2]].concat(), "bot: {bot}");
            assert_eq!(requests.iter().map(|r| r.0).collect::<HashSet<_>>().len(), 4, "bot: {bot}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn many_small_downloads_by_a_bot_at_once_all_go_at_once() {
        let small = 200 << 10;
        let (client, mut rx) = Client::scripted_raw((0..50).map(|_| file(vec![1; small])).collect());
        on_eight(&client, 2, small);
        let start = Instant::now();
        let client = &client;
        let download = |_| async move { client.download_media(document(2, small)).await };
        let (bytes, after) = tokio::join!(try_join_all((0..50).map(download)), sent_after(&mut rx, start, 50));
        assert!(bytes.unwrap().iter().all(|b| b.len() == small));
        assert_eq!(after, [Duration::ZERO; 50]);
    }

    #[tokio::test(start_paused = true)]
    async fn two_bot_downloads_from_one_dc_keep_one_getfile_on_each_connection() {
        let (client, c) = (Client::offline(), CHUNK as usize);
        let mut dc = slow_dc(&client, 8);
        let start = Instant::now();
        let (one, two) = (document(2, 20 * c), document(2, 20 * c));
        let (one, two) = (async { client.download_media(one).await }, async { client.download_media(two).await });
        let (one, two) = tokio::join!(one, two);
        assert_eq!((one.unwrap().len(), two.unwrap().len()), (20 * c, 20 * c));
        let requests = requests(&mut dc, start);
        assert_eq!(requests.len(), 40);
        assert!(requests.iter().all(|r| r.2 == 1), "{requests:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_lease_short_of_connections_keeps_one_getfile_on_each() {
        let (mut client, c) = (Client::offline(), CHUNK as usize);
        // Every connection the lease would add fails to open, so it goes on with the 6 in the pool.
        let refuse = |_: SocketAddr| async {
            Err::<tokio::io::DuplexStream, _>(io::Error::new(io::ErrorKind::ConnectionRefused, "no route"))
        };
        Arc::get_mut(&mut client.0).unwrap().options.connection_factory = Some(Arc::new(refuse));
        let mut dc = slow_dc(&client, 6);
        let start = Instant::now();
        assert_eq!(client.download_media(document(2, 20 * c)).await.unwrap().len(), 20 * c);
        let requests = requests(&mut dc, start);
        assert_eq!(requests.iter().map(|r| r.0).collect::<HashSet<_>>().len(), 6);
        assert!(requests.iter().all(|r| r.2 == 1), "{requests:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_bots_downloads_of_unknown_size_at_once_all_go_at_once() {
        let client = Client::offline();
        // A 30 KiB photo: one short chunk ends it.
        let mut dc = slow_dc_answering(&client, 8, || file(vec![1; 30 << 10]));
        let start = Instant::now();
        // As by file_id: no size.
        let by_file_id = || FileLocation { file_size: None, ..document(2, 0) };
        let client = &client;
        let download = |_| async move { client.download_media(by_file_id()).await };
        let photos = try_join_all((0..20).map(download)).await.unwrap();
        assert!(photos.iter().all(|p| p.len() == 30 << 10));
        let requests = requests(&mut dc, start);
        assert_eq!(requests.iter().map(|r| r.1).collect::<Vec<_>>(), [Duration::ZERO; 20]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_bots_short_range_of_a_big_file_goes_as_a_users() {
        let (client, c) = (Client::offline(), CHUNK as usize);
        let mut dc = slow_dc(&client, 8);
        let start = Instant::now();
        let client = &client;
        // 1 MiB of a 64 MiB file, four times at once: ungated and unpaced, so both chunks of each go at once.
        let download = |_| async move { client.download_media(document(2, 128 * c)).offset(0).limit(1 << 20).await };
        let ranges = try_join_all((0..4).map(download)).await.unwrap();
        assert!(ranges.iter().all(|r| r.len() == 2 * c));
        assert_eq!(requests(&mut dc, start).iter().map(|r| r.1).collect::<Vec<_>>(), [Duration::ZERO; 8]);
    }

    #[tokio::test(start_paused = true)]
    async fn downloads_from_one_dc_share_its_pace() {
        let c = CHUNK as usize;
        let (client, mut rx) = Client::scripted_raw((0..32).map(|_| file(vec![1; c])).collect());
        let (start, one, two) = (Instant::now(), on_eight(&client, 2, 16 * c), on_eight(&client, 2, 16 * c));
        let (one, two) = (async { client.download_media(one).await }, async { client.download_media(two).await });
        let (one, two, after) = tokio::join!(one, two, sent_after(&mut rx, start, 32));
        assert_eq!((one.unwrap().len(), two.unwrap().len()), (16 * c, 16 * c));
        in_turn(&after);
    }

    #[tokio::test(start_paused = true)]
    async fn downloads_from_two_dcs_are_paced_apart() {
        let c = CHUNK as usize;
        let replies = || (0..16).map(|_| file(vec![1; c])).collect();
        let (client, mut rx) = Client::scripted_raw(replies());
        let (away, mut away_rx) = Session::scripted(replies());
        (0..8).for_each(|_| client.0.transfers.insert(client.dc(4).unwrap(), &away));
        let (start, two, four) = (Instant::now(), on_eight(&client, 2, 16 * c), document(4, 16 * c));
        let (two, four) = (async { client.download_media(two).await }, async { client.download_media(four).await });
        let sent = async { tokio::join!(sent_after(&mut rx, start, 16), sent_after(&mut away_rx, start, 16)) };
        let (two, four, (home, away)) = tokio::join!(two, four, sent);
        assert!(two.is_ok() && four.is_ok());
        in_turn(&home);
        in_turn(&away);
    }

    #[tokio::test(start_paused = true)]
    async fn small_files_are_not_held_back() {
        let small = 100 << 10;
        let (client, mut rx) = Client::scripted_raw((0..3).map(|_| file(vec![1; small])).collect());
        let start = Instant::now();
        for _ in 0..3 {
            assert_eq!(client.download_media(on_eight(&client, 2, small)).await.unwrap().len(), small);
        }
        assert_eq!((start.elapsed(), drain(&mut rx).len()), (Duration::ZERO, 3));
    }

    #[tokio::test(start_paused = true)]
    async fn a_bots_download_follows_the_rate_set_on_the_builder() {
        let c = CHUNK as usize;
        // Unpaced, and a chunk a second.
        for (rate, turn) in [(None, Duration::ZERO), (Some(CHUNK as u64), Duration::from_secs(1))] {
            let (mut client, mut rx) = Client::scripted_raw((0..16).map(|_| file(vec![1; c])).collect());
            let lane = Lane { connections: None, max_bytes_per_sec: Some(rate) };
            Arc::get_mut(&mut client.0).unwrap().transfer_settings.download = lane;
            let (start, location) = (Instant::now(), on_eight(&client, 2, 16 * c));
            let download = async { client.download_media(location).await };
            let (bytes, after) = tokio::join!(download, sent_after(&mut rx, start, 16));
            assert_eq!(bytes.unwrap().len(), 16 * c);
            assert_eq!(after, (0..16).map(|k| turn * k).collect::<Vec<_>>());
        }
    }
}
