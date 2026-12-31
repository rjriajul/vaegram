mod auth;
pub(crate) mod cdn;
mod events;
pub(crate) mod internals;
pub(crate) mod no_updates;
mod outbox;
pub(crate) mod pacer;
mod pfs;
mod quota;
mod rate_limiter;
mod replay;
mod retry;
mod service;
#[cfg(test)]
pub(crate) mod test_dc;
#[cfg(test)]
mod tests;
pub(crate) mod transfer;
#[cfg(all(test, feature = "websocket"))]
mod ws_tests;

pub(crate) use events::Affected;
#[cfg(feature = "unstable-raw")]
pub use events::Events;
#[cfg(not(feature = "unstable-raw"))]
pub(crate) use events::Events;
#[cfg(feature = "plugins")]
pub(crate) use events::{ErrorWatcher, Watcher};
pub use internals::data_center::Dc;
pub use rate_limiter::{ChatRateLimits, RateCategory, RateLimiter, RateLimits};
pub use replay::Replay;
pub(crate) use retry::Tally;
pub use retry::{AutoSleep, NoRetries, Retry, RetryContext, RetryPolicy};

use std::collections::{HashMap, VecDeque};
use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::MissedTickBehavior;

use crate::connection::{Connection, Device, MAX_PACKET, Options, Proxy, Reader, Writer};
use crate::crypto::rsa::PublicKey;
use crate::crypto::{mtproto, random};
use crate::enums::ClientEvent;
use crate::errors::{Error, Result, RpcError};
use crate::raw::core::{gzip_packed, msg_container, request_bytes};
use crate::raw::{Deserializable, Identifiable, LAYER, RemoteCall, Serializable, base, functions, types};
use crate::storage::session_string::NO_AUTH_KEY;
use crate::types::Json;
use internals::{MsgId, SeqNo, ServerMsgIds};
use outbox::{MAX_CONTAINER_MSGS, MAX_IDS};
use pfs::Pfs;

const RPC_RESULT: u32 = 0xf35c6d01;
const RPC_ERROR: u32 = <types::RpcError as Identifiable>::CONSTRUCTOR_ID;
const BAD_SERVER_SALT: u32 = <types::BadServerSalt as Identifiable>::CONSTRUCTOR_ID;
const BAD_MSG_NOTIFICATION: u32 = <types::BadMsgNotification as Identifiable>::CONSTRUCTOR_ID;
const NEW_SESSION_CREATED: u32 = <types::NewSessionCreated as Identifiable>::CONSTRUCTOR_ID;
const PONG: u32 = <types::Pong as Identifiable>::CONSTRUCTOR_ID;
const MSGS_STATE_REQ: u32 = <types::MsgsStateReq as Identifiable>::CONSTRUCTOR_ID;
const MSGS_ALL_INFO: u32 = <types::MsgsAllInfo as Identifiable>::CONSTRUCTOR_ID;
const MSGS_STATE_INFO: u32 = <types::MsgsStateInfo as Identifiable>::CONSTRUCTOR_ID;
const MSG_DETAILED_INFO: u32 = <types::MsgDetailedInfo as Identifiable>::CONSTRUCTOR_ID;
const MSG_NEW_DETAILED_INFO: u32 = <types::MsgNewDetailedInfo as Identifiable>::CONSTRUCTOR_ID;
const MSG_RESEND_REQ: u32 = <types::MsgResendReq as Identifiable>::CONSTRUCTOR_ID;
const MSGS_ACK: u32 = <types::MsgsAck as Identifiable>::CONSTRUCTOR_ID;

const HANDSHAKE_ATTEMPTS: usize = 3;
const PING_EVERY: Duration = Duration::from_secs(60);
// No reads at all, not even a pong, for this long: the link died without the OS noticing.
const DEAD_AFTER: Duration = Duration::from_secs(75);
// With requests waiting, silence gets a ping sooner and a shorter deadline, so a dead NAT mapping doesn't
// stall them for DEAD_AFTER. A main connection counts silence from the last packet read, the last bytes of one still
// coming in at MIN_RATE or more, or the first request sent since, so it's probed 10 s and dropped 20 s after the
// latest of them. A transfer connection counts it from when the bytes the server isn't known to have got could have
// reached it at MIN_RATE, counted from the last proof that bytes arrived (an answer, ack or pong): the probe is a
// write and starts the silence over, so it's probed 10 s and dropped about 30 s after that.
const PROBE_AFTER: Duration = Duration::from_secs(10);
const PROBE_DEAD_AFTER: Duration = Duration::from_secs(20);
// Fewer acks than this wait for the next request to carry them, or for ACK_EVERY.
const ACKS_THRESHOLD: usize = 64;
const RECONNECT_DELAY: Duration = Duration::from_millis(500);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);
// A connection that served this long is redialed almost at once when it is lost. One that drops sooner isn't, so a
// server that keeps dropping connections sees no more than one quick dial a minute.
const GOOD_LINK: Duration = Duration::from_secs(60);
// A close on a packet that failed its checks this soon after the one before counts as the same trouble, so the
// reconnect after it backs off longer. More than the longest backoff, so a link that spoils every new connection
// stays at it.
const BAD_CLOSE_WINDOW: Duration = Duration::from_secs(60);
// A server that accepts the connection but never finishes the key exchange.
const KEY_EXCHANGE_TIMEOUT: Duration = Duration::from_secs(20);
const TICK: Duration = Duration::from_secs(1);
const ACK_EVERY: Duration = Duration::from_secs(15);
// How long a close waits for a report of the connection coming back, which runs the user's listener: past it the
// close goes ahead, as with `closed` set the report brings nothing back after the listener returns. Short in tests,
// which wait it out in real time.
#[cfg(not(test))]
const REPORT_WAIT: Duration = Duration::from_secs(5);
#[cfg(test)]
const REPORT_WAIT: Duration = Duration::from_millis(500);

type Answer = Result<Vec<u8>>;

/// The TL body of a [`Session::detached`] session's answer, to come.
#[cfg(feature = "bot-api")]
pub(crate) type Reply = std::pin::Pin<Box<dyn Future<Output = Result<Vec<u8>>> + Send>>;

/// What answers a [`Session::detached`] session's requests, given each one's name and TL body.
#[cfg(feature = "bot-api")]
pub(crate) type Responder = Arc<dyn Fn(&'static str, Vec<u8>) -> Reply + Send + Sync>;

/// The body and tag of each request a scripted test session took.
#[cfg(test)]
pub(crate) type TaggedBodies = mpsc::UnboundedReceiver<(Vec<u8>, Option<u64>)>;

struct Request {
    name: &'static str,
    body: Vec<u8>,
    tag: Option<u64>,
    answer: oneshot::Sender<Answer>,
}

unstable_raw_pub! {
    /// One push from the server, at the session level, where requests and answers are raw TL too.
    ///
    /// Experimental (`unstable-raw`): may change or go away in any release.
    struct Incoming {
        pub(crate) updates: base::Updates,
        pub(crate) from_request: bool,
    }
}

impl Incoming {
    /// Experimental (`unstable-raw`): may change or go away in any release.
    #[cfg(feature = "unstable-raw")]
    pub fn into_updates(self) -> base::Updates {
        self.updates
    }

    /// Sent back as the answer to one of this session's own requests, not pushed.
    #[cfg(feature = "unstable-raw")]
    pub fn from_request(&self) -> bool {
        self.from_request
    }
}

/// How one request ended, as reported to an [`Observer`].
#[derive(Debug)]
#[non_exhaustive]
pub struct Call<'a> {
    /// Wrappers such as `invokeWithLayer` give their own name; `request` holds the whole call.
    pub name: &'static str,
    /// The msg_id it was last sent under; 0 if it never went out.
    pub msg_id: i64,
    /// The whole call as sent, credentials included (bot tokens, SRP proofs, exported authorizations): don't log
    /// it as is. A recording keeps the redacted form; `request_json` (with the `json` feature) gives it as JSON.
    pub request: &'a [u8],
    /// From when the connection's task took the request in to its end, re-sends included.
    pub duration: Duration,
    /// The answer's TL bytes, or the error the caller got. A caller that stopped waiting got `Error::Timeout`. The
    /// bytes hold credentials too (exported authorizations, login tokens, temporary passwords): don't log them as
    /// they are. `result_json` (with the `json` feature) gives the answer with them cut.
    pub result: Result<&'a [u8], &'a Error>,
    /// The data center the request went to.
    pub dc: i32,
    /// 0 for the main connection; file transfers number theirs per DC, from 1.
    pub connection: u32,
    /// Times it went out again: after a bad_server_salt, a bad_msg_notification or a lost connection.
    pub resent: u16,
    /// The tag of the innermost [`tagged`](crate::observe::tagged) the request was sent inside, read on the
    /// sending task when it sent it; `None` for a request sent outside one, and for what vaegram sends on its own:
    /// pings, everything `run` and `compose` send (the account and update state at start, the dispatcher's
    /// `getDifference`, the difference `recover_gaps` asks for), hooks and handlers. Requests a vaegram method sends
    /// from a task it starts for that call (a message stream, a repeated chat action) carry the caller's tag, and a
    /// re-sent request keeps its own.
    pub tag: Option<u64>,
}

#[cfg(feature = "json")]
impl Call<'_> {
    /// [`request`](Self::request) as JSON in the shape of [`ToJson`](crate::raw::ToJson), with credentials cut as
    /// a [recording](crate::storage::recording) cuts them: a call that carries one comes out as its outermost name
    /// only, such as `{"cut":"auth.signIn"}`, or `{"cut":"invokeWithLayer"}` when it went out wrapped.
    pub fn request_json(&self) -> String {
        crate::storage::recording::request_json(self.request)
    }

    /// The answer as JSON in the shape of [`ToJson`](crate::raw::ToJson), read as the type the request returns, so
    /// a bare vector such as the answer to `users.getUsers` comes out whole. As in a
    /// [recording](crate::storage::recording), the answer to a request that was cut is cut too, as is one that holds
    /// a credential itself: only its name is left, such as `{"cut":"auth.authorization"}`. `None` when
    /// [`result`](Self::result) is an error; the error itself carries no credentials.
    pub fn result_json(&self) -> Option<String> {
        self.result.ok().map(|answer| crate::storage::recording::answer_json(self.request, answer))
    }
}

/// The per-request hook: it runs on the connection's task for every request that ends, so it should return
/// quickly. Connection-level events (reconnects, dropped packets) go to `Client::on_event`.
#[derive(Clone)]
pub struct Observer(pub Arc<dyn Fn(&Call<'_>) + Send + Sync>);

impl std::fmt::Debug for Observer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Observer")
    }
}

unstable_raw_pub! {
    /// The updates a main session receives, in arrival order, for the dispatcher. It holds
    /// [`Options::updates_capacity`](crate::connection::Options::updates_capacity) batches; past that, batches are
    /// dropped and an `UpdatesTooLong` stands in for them.
    ///
    /// Experimental (`unstable-raw`): may change or go away in any release.
    struct UpdatesRx {
        rx: mpsc::Receiver<Incoming>,
        pub(crate) events: Arc<Events>,
    }
}

impl UpdatesRx {
    /// The next batch of updates; `None` once the session's task has ended. Updates that were dropped because the
    /// queue was full come back as one `UpdatesTooLong`, after `ClientEvent::UpdatesDropped` fires.
    pub async fn recv(&mut self) -> Option<Incoming> {
        loop {
            let (count, unrecoverable) = self.events.take_dropped();
            if count > 0 {
                self.events.emit(ClientEvent::UpdatesDropped { count, unrecoverable });
                return Some(Incoming { updates: base::Updates::UpdatesTooLong, from_request: false });
            }
            if let Some(affected) = self.events.take_affected() {
                return Some(Incoming { updates: affected.into_updates(), from_request: true });
            }
            if let Some(updates) = self.events.take_nested() {
                return Some(Incoming { updates, from_request: true });
            }
            tokio::select! {
                incoming = self.rx.recv() => return incoming,
                () = self.events.wake.notified() => {}
            }
        }
    }

    /// A queue of `capacity` batches: at least 1, and at most what tokio's bounded channels take
    /// (`Semaphore::MAX_PERMITS`, far past any memory), which they refuse by panicking.
    fn queue(capacity: usize) -> (mpsc::Sender<Incoming>, mpsc::Receiver<Incoming>) {
        mpsc::channel(capacity.clamp(1, tokio::sync::Semaphore::MAX_PERMITS))
    }

    /// A queue fed through the returned sender instead of a connection, for a client whose updates come from
    /// elsewhere (the Bot API's `getUpdates`).
    #[cfg(feature = "bot-api")]
    pub(crate) fn detached(capacity: usize, events: Arc<Events>) -> (mpsc::Sender<Incoming>, UpdatesRx) {
        let (tx, rx) = UpdatesRx::queue(capacity);
        (tx, UpdatesRx { rx, events })
    }

    /// A queue nothing ever arrives on, for a client with no connection.
    pub(crate) fn offline() -> UpdatesRx {
        UpdatesRx { rx: mpsc::channel(1).1, events: Arc::default() }
    }

    #[cfg(test)]
    pub(crate) fn channel() -> (mpsc::Sender<Incoming>, UpdatesRx) {
        UpdatesRx::channel_with(Arc::default())
    }

    /// A queue of 8 batches fed through the sender, for a test client's pushed updates.
    pub(crate) fn channel_with(events: Arc<Events>) -> (mpsc::Sender<Incoming>, UpdatesRx) {
        let (tx, rx) = mpsc::channel(8);
        (tx, UpdatesRx { rx, events })
    }
}

unstable_raw_pub! {
    /// One MTProto session with a data center: an auth key and an encrypted connection that a background task owns.
    /// The task pings, reconnects with backoff after a failure and sends the waiting requests again. Clones share
    /// the connection; it closes once every clone is dropped.
    ///
    /// Experimental (`unstable-raw`): may change or go away in any release.
    #[derive(Clone)]
    struct Session {
        requests: mpsc::UnboundedSender<Request>,
        dc_id: i32,
        auth_key: [u8; 256],
        // When this process made the permanent key; a bind under a newer one may be refused while it propagates.
        key_made: Option<tokio::time::Instant>,
        options: Arc<Options>,
        pfs: Option<Arc<[u8]>>,
        learned: Arc<Learned>,
        control: Arc<Control>,
    }
}

/// The server salt and the clock offset, saved so a restart skips the first bad_server_salt and starts with
/// msg_ids the server accepts.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Salt {
    /// The salt Telegram last gave this session, sent in every encrypted message.
    pub value: i64,
    /// Server time minus local time, in seconds.
    pub time_offset: i64,
}

impl Salt {
    /// A server salt and the clock offset (server time minus local time, in seconds) it was learned with.
    pub fn new(value: i64, time_offset: i64) -> Self {
        Salt { value, time_offset }
    }
}

/// A permanent key this process already has.
#[derive(Clone, Copy)]
pub(crate) struct Known {
    pub(crate) key: [u8; 256],
    pub(crate) salt: Salt,
    /// When this process made it; `None` for a stored key.
    pub(crate) made: Option<tokio::time::Instant>,
}

#[derive(Default)]
struct Learned {
    salt: AtomicI64,
    time_offset: AtomicI64,
    // Server time minus local time as the newest message from the server showed it. `time_offset` is only
    // corrected when Telegram refuses a msg_id, so it misses a local clock that moved since it was saved.
    seen_offset: AtomicI64,
}

// Close and restart are signals to the task that owns the connection, so it never races another owner.
#[derive(Default)]
struct Control {
    closed: AtomicBool,
    // Bit 0: a restart was asked for. The rest: how many times the task dropped its connection to reconnect. One
    // word, so a restart asked for over a connection already being replaced can't outlive the reconnect.
    restart: AtomicU64,
    // Whether the task has a working connection: set as the link goes down and comes back, cleared when it ends.
    connected: AtomicBool,
    // The transport error that ended the task, such as 404 for a key the server lost; 0 for none.
    ended_with: AtomicI32,
    // notify_one keeps a permit, so a runner busy elsewhere still sees the signal on its next wait.
    wake: Notify,
    // Shared by every lease of this connection, so a large bot download keeps one getFile out on it in all.
    gate: pacer::Gate,
    // When the connection came up after a drop, with the count of drops it came after.
    up: std::sync::Mutex<Option<(u64, tokio::time::Instant)>>,
    // The thread reporting the connection back, while it does: `close` waits for that to end, so nothing reports it
    // back after `close` returned; for REPORT_WAIT at most, and not when it comes from inside the report.
    reporter: std::sync::Mutex<Option<std::thread::ThreadId>>,
    reported: std::sync::Condvar,
}

/// The task reporting its connection back, for as long as this lives; see [`Control::reporting`].
struct Reporting<'a>(&'a Control);

impl Drop for Reporting<'_> {
    fn drop(&mut self) {
        *self.0.reporter.lock().unwrap() = None;
        self.0.reported.notify_all();
    }
}

impl Control {
    fn close(&self) {
        let me = std::thread::current().id();
        let reporter = self.reporter.lock().unwrap();
        self.closed.store(true, Ordering::Release);
        let reporting = |thread: &mut Option<std::thread::ThreadId>| thread.is_some_and(|t| t != me);
        let (reporter, _) = self.reported.wait_timeout_while(reporter, REPORT_WAIT, reporting).unwrap();
        drop(reporter);
        self.wake.notify_one();
    }

    /// Starts reporting the connection back, unless it was closed first; a close from now on waits until the
    /// report is done, or REPORT_WAIT has gone by.
    fn reporting(&self) -> Option<Reporting<'_>> {
        let mut reporter = self.reporter.lock().unwrap();
        if self.closed() {
            return None;
        }
        *reporter = Some(std::thread::current().id());
        Some(Reporting(self))
    }

    fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Notes the transport error the task ends with.
    fn end(&self, code: i32) {
        self.ended_with.store(code, Ordering::Release);
    }

    fn ask_restart(&self) {
        self.restart.fetch_or(1, Ordering::AcqRel);
        self.wake.notify_one();
    }

    /// Asks for a restart only while the task holds the connection it held when `drops` said `seen`.
    fn ask_restart_of(&self, seen: u64) {
        let (held, asked) = (seen << 1, (seen << 1) | 1);
        if self.restart.compare_exchange(held, asked, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            self.wake.notify_one();
        }
    }

    /// Takes a restart asked for, if any.
    fn take_restart(&self) -> bool {
        self.restart.fetch_and(!1, Ordering::AcqRel) & 1 == 1
    }

    /// The task drops its connection to reconnect: from now on a restart asked for over it is refused, and one
    /// asked for before is taken by the reconnect's first attempt.
    fn dropped(&self) {
        self.restart.fetch_add(2, Ordering::AcqRel);
    }

    /// How many times the task dropped its connection to reconnect.
    fn drops(&self) -> u64 {
        self.restart.load(Ordering::Acquire) >> 1
    }

    /// Notes that the connection came up after the latest drop.
    fn came_up(&self) {
        *self.up.lock().unwrap() = Some((self.drops(), tokio::time::Instant::now()));
    }

    /// When the connection the task holds came up, and how many drops it came after: `None` for the first one and
    /// while it reconnects.
    fn up_since(&self) -> Option<(u64, tokio::time::Instant)> {
        let up = *self.up.lock().unwrap();
        up.filter(|&(drops, _)| drops == self.drops())
    }

    /// Runs `step` unless the connection is closed first, which gives `None`. A restart asked for meanwhile is taken:
    /// the connection being opened is that restart.
    async fn unless_closed<T>(&self, step: impl Future<Output = T>) -> Option<T> {
        let mut step = std::pin::pin!(step);
        loop {
            tokio::select! {
                out = &mut step => return (!self.closed()).then_some(out),
                () = self.wake.notified() => {
                    if self.closed() {
                        return None;
                    }
                    self.take_restart();
                }
            }
        }
    }
}

impl Session {
    /// `auth_key` is a stored key with the salt last saved for it; `None` makes a new one. With `pfs`, the
    /// traffic runs under a temporary key bound to it, and `pfs` is the request sent right after each bind.
    pub async fn connect(
        dc: Dc,
        auth_key: Option<([u8; 256], Salt)>,
        options: &Options,
        events: Arc<Events>,
        pfs: Option<Vec<u8>>,
    ) -> Result<(Session, UpdatesRx)> {
        let (tx, rx) = UpdatesRx::queue(options.updates_capacity);
        let pfs = pfs.map(Arc::from);
        let auth_key = auth_key.map(|(key, salt)| Known { key, salt, made: None });
        let session = Session::open(dc, auth_key, None, options, events.clone(), Role::Main(tx), pfs).await?;
        Ok((session, UpdatesRx { rx, events }))
    }

    /// A session with no connection: `respond` answers each request, by its name and TL body, with the TL body of
    /// the answer. For a client that talks to Telegram another way (the Bot API over HTTP). It counts as connected
    /// until it is closed, after which requests fail with `Error::Disconnected`.
    #[cfg(feature = "bot-api")]
    pub(crate) fn detached(options: &Options, respond: Responder) -> Session {
        let (requests, mut rx) = mpsc::unbounded_channel::<Request>();
        let control = Arc::new(Control::default());
        control.connected.store(true, Ordering::Release);
        let task_control = control.clone();
        tokio::spawn(async move {
            while let Some(request) = rx.recv().await {
                let Request { name, body, answer, .. } = request;
                if task_control.closed() {
                    let _ = answer.send(Err(Error::Disconnected));
                    continue;
                }
                let reply = respond(name, body);
                tokio::spawn(async move {
                    let _ = answer.send(reply.await);
                });
            }
        });
        let (options, learned) = (Arc::new(options.clone()), Arc::default());
        Session { requests, dc_id: 0, auth_key: NO_AUTH_KEY, key_made: None, options, pfs: None, learned, control }
    }

    fn local(requests: mpsc::UnboundedSender<Request>) -> Session {
        let (options, learned, control) = (Arc::default(), Arc::default(), Arc::default());
        Session { requests, dc_id: 2, auth_key: NO_AUTH_KEY, key_made: None, options, pfs: None, learned, control }
    }

    #[cfg(test)]
    pub(crate) fn set_options(&mut self, options: Options) {
        self.options = Arc::new(options);
    }

    /// A session with no connection: every request fails with `Error::Disconnected`.
    pub(crate) fn offline() -> Session {
        Session::local(mpsc::unbounded_channel().0)
    }

    #[cfg(test)]
    pub(crate) fn scripted(replies: Vec<Result<Vec<u8>>>) -> (Session, mpsc::UnboundedReceiver<Vec<u8>>) {
        Session::scripted_as(replies, |r| std::mem::take(&mut r.body))
    }

    /// [`scripted`](Self::scripted), handing back each request's tag along with its body.
    #[cfg(test)]
    pub(crate) fn scripted_tags(replies: Vec<Result<Vec<u8>>>) -> (Session, TaggedBodies) {
        Session::scripted_as(replies, |r| (std::mem::take(&mut r.body), r.tag))
    }

    #[cfg(test)]
    fn scripted_as<T: Send + 'static>(
        replies: Vec<Result<Vec<u8>>>,
        seen: fn(&mut Request) -> T,
    ) -> (Session, mpsc::UnboundedReceiver<T>) {
        let (log, sent) = mpsc::unbounded_channel();
        let mut replies = replies.into_iter();
        let session = Session::driven(move |mut request| {
            let _ = log.send(seen(&mut request));
            if let Some(reply) = replies.next() {
                let _ = request.answer.send(reply);
            }
            std::future::ready(())
        });
        (session, sent)
    }

    /// A session whose requests go to `respond` on a spawned task, one at a time in the order they were sent. A
    /// request whose answer `respond` drops fails.
    fn driven<F, Fut>(mut respond: F) -> Session
    where
        F: FnMut(Request) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let (requests, mut rx) = mpsc::unbounded_channel::<Request>();
        tokio::spawn(async move {
            while let Some(request) = rx.recv().await {
                respond(request).await;
            }
        });
        Session::local(requests)
    }

    /// A session for [`crate::test`] that answers each request with `respond(name, body, tag)`, on a task of its
    /// own, in the order they were sent; `options` holds its retry policy. Needs a Tokio runtime.
    pub(crate) fn responding<F>(options: Options, mut respond: F) -> Session
    where
        F: FnMut(&'static str, Vec<u8>, Option<u64>) -> Result<Vec<u8>> + Send + 'static,
    {
        let mut session = Session::driven(move |request| {
            let Request { name, body, tag, answer } = request;
            let _ = answer.send(respond(name, body, tag));
            std::future::ready(())
        });
        session.options = Arc::new(options);
        session
    }

    /// A session that takes requests and never answers them.
    #[cfg(test)]
    pub(crate) fn silent() -> (Session, mpsc::UnboundedReceiver<Vec<u8>>) {
        Session::answering(Vec::new())
    }

    /// A session that answers the first requests with `replies`, in order, and never answers the ones after.
    #[cfg(test)]
    pub(crate) fn answering(replies: Vec<Result<Vec<u8>>>) -> (Session, mpsc::UnboundedReceiver<Vec<u8>>) {
        let (bodies, sent) = mpsc::unbounded_channel();
        let (mut replies, mut held) = (replies.into_iter(), Vec::new());
        let session = Session::driven(move |request| {
            let _ = bodies.send(request.body);
            match replies.next() {
                Some(reply) => drop(request.answer.send(reply)),
                None => held.push(request.answer),
            }
            std::future::ready(())
        });
        (session, sent)
    }

    /// A session that answers each request with `reply()` `delay` after it came, and logs when each came and how
    /// many it had unanswered then, that one included.
    #[cfg(test)]
    pub(crate) fn slow(
        delay: Duration,
        reply: fn() -> Result<Vec<u8>>,
    ) -> (Session, mpsc::UnboundedReceiver<(tokio::time::Instant, usize)>) {
        let (log, came) = mpsc::unbounded_channel();
        let out = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let session = Session::driven(move |request| {
            let _ = log.send((tokio::time::Instant::now(), out.fetch_add(1, Ordering::SeqCst) + 1));
            let out = out.clone();
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                out.fetch_sub(1, Ordering::SeqCst);
                let _ = request.answer.send(reply());
            });
            std::future::ready(())
        });
        (session, came)
    }

    /// A connection for file parts only. The server keeps initConnection's client info with the auth key
    /// (https://core.telegram.org/api/invoking#saving-client-info), so an authorized key needs no second one,
    /// unless `pfs` puts it under a temporary key.
    pub(crate) async fn connect_transfer(
        dc: Dc,
        auth_key: Option<Known>,
        cdn_key: Option<&PublicKey>,
        options: &Options,
        events: Arc<Events>,
        pfs: Option<Arc<[u8]>>,
        connection: u32,
    ) -> Result<Session> {
        Session::open(dc, auth_key, cdn_key, options, events, Role::Transfer(connection), pfs).await
    }

    async fn open(
        dc: Dc,
        auth_key: Option<Known>,
        cdn_key: Option<&PublicKey>,
        options: &Options,
        events: Arc<Events>,
        role: Role,
        pfs: Option<Arc<[u8]>>,
    ) -> Result<Session> {
        // Every dial with a known key passes here, main or transfer, whatever store or pool the key came from: one no
        // key exchange gives would seal the traffic with a key everyone knows.
        if auth_key.is_some_and(|k| crate::storage::session_string::is_no_key(&k.key)) {
            return Err(Error::InvalidSession(crate::storage::session_string::NO_KEY));
        }
        let (updates, connection) = match role {
            Role::Main(updates) => (Some(updates), 0),
            Role::Transfer(connection) => (None, connection),
        };
        let key_made = auth_key.map_or_else(|| Some(tokio::time::Instant::now()), |k| k.made);
        let (mut conn, auth_key, salt, clock_synced) =
            handshake(dc, auth_key.map(|k| (k.key, k.salt)), cdn_key, options).await?;
        let options = Arc::new(options.clone());
        let mut runner = match &pfs {
            None => Runner::new(dc, options.clone(), conn, (auth_key, salt, clock_synced), events, updates),
            Some(init) => {
                let temp = create_key(&mut conn, dc, &server_key(dc), Some(pfs::TEMP_KEY_LIFETIME)).await?;
                let expires_at = internals::now() + temp.time_offset + pfs::TEMP_KEY_LIFETIME as i64;
                let key = (temp.auth_key, Salt { value: temp.salt, time_offset: temp.time_offset }, true);
                let mut runner = Runner::new(dc, options.clone(), conn, key, events, updates);
                runner.pfs = Some(Pfs::new(auth_key, key_made, init.to_vec(), expires_at));
                runner
            }
        };
        runner.connection = connection;
        let (learned, control) = (runner.learned.clone(), runner.control.clone());
        let (requests_tx, requests) = mpsc::unbounded_channel();
        tokio::spawn(runner.run(requests));
        Ok(Session { requests: requests_tx, dc_id: dc.id, auth_key, key_made, options, pfs, learned, control })
    }

    /// Ends the connection for good: waiting and later requests fail with `Error::Disconnected`.
    pub(crate) fn close(&self) {
        self.control.close();
    }

    /// What a request that reaches the session once it ended fails with: the transport error that ended it, such as
    /// 404 for a key the server lost, or `Error::Disconnected` for any other end and once it was closed.
    pub(crate) fn ended(&self) -> Error {
        match self.control.ended_with.load(Ordering::Acquire) {
            code if code != 0 && !self.control.closed() => Error::Transport(code),
            _ => Error::Disconnected,
        }
    }

    /// Returns once the connection's task is over, its last link report made.
    pub(crate) async fn gone(&self) {
        self.requests.closed().await;
    }

    /// Drops the connection and reconnects at once, the way a lost one comes back.
    pub(crate) fn restart(&self) -> Result<()> {
        if self.requests.is_closed() || self.control.closed() {
            return Err(Error::Disconnected);
        }
        self.control.ask_restart();
        Ok(())
    }

    /// How many times the connection was dropped to reconnect so far; for [`restart_since`](Self::restart_since).
    pub(crate) fn reconnects(&self) -> u64 {
        self.control.drops()
    }

    /// When the connection came up after its latest drop, and the [`reconnects`](Self::reconnects) count it came up
    /// at: `None` for the first connection and while it reconnects.
    pub(crate) fn up_since(&self) -> Option<(u64, tokio::time::Instant)> {
        self.control.up_since()
    }

    /// What lets a gated part out on this connection; see [`pacer::Pace`].
    pub(crate) fn gate(&self) -> &pacer::Gate {
        &self.control.gate
    }

    /// [`restart`](Self::restart), unless the connection was dropped since [`reconnects`](Self::reconnects) said
    /// `seen`, even if it hasn't come back yet: a request sent before that goes again on the new connection, and
    /// parts that timed out together on one dead connection cost one reconnect, not one each.
    pub(crate) fn restart_since(&self, seen: u64) -> Result<()> {
        if self.requests.is_closed() || self.control.closed() {
            return Err(Error::Disconnected);
        }
        self.control.ask_restart_of(seen);
        Ok(())
    }

    /// Whether the connection is up: `false` while it reconnects and once it is closed or ended.
    pub(crate) fn is_connected(&self) -> bool {
        !self.control.closed() && self.control.connected.load(Ordering::Acquire)
    }

    /// The key, with its salt and when this process made it, for another connection on it.
    pub(crate) fn known_key(&self) -> Known {
        Known { key: self.auth_key, salt: self.salt(), made: self.key_made }
    }

    /// The data center this session is connected to. It never changes: moving to another data center takes a new
    /// session.
    pub fn dc_id(&self) -> i32 {
        self.dc_id
    }

    /// The permanent auth key: the login itself, so keep it secret. With PFS, traffic runs under a temporary key
    /// bound to this one.
    pub fn auth_key(&self) -> &[u8; 256] {
        &self.auth_key
    }

    pub(crate) fn options(&self) -> &Options {
        &self.options
    }

    pub(crate) fn pfs(&self) -> bool {
        self.pfs.is_some()
    }

    pub(crate) fn downgrade(&self) -> WeakSession {
        let (requests, options, pfs) = (self.requests.downgrade(), self.options.clone(), self.pfs.clone());
        let (learned, control, key_made) = (self.learned.clone(), self.control.clone(), self.key_made);
        let (dc_id, auth_key) = (self.dc_id, self.auth_key);
        WeakSession { requests, dc_id, auth_key, key_made, options, pfs, learned, control }
    }

    /// What the retry policy says about a failed request, `error`, whose failures and sleeps so far `tally` holds,
    /// this one counted: `Continue(wait)` to sleep `wait` and send it again. A FLOOD_WAIT reaches the policy shortened
    /// to `cap` and at least a second; `file_part` says the request is a part of an upload or download.
    pub(crate) fn should_retry(
        &self,
        request: &'static str,
        error: &Error,
        tally: Tally,
        cap: Option<Duration>,
        file_part: bool,
    ) -> ControlFlow<(), Duration> {
        let flood_wait = error.flood_wait().map(|wait| wait.max(Duration::from_secs(1)));
        let flood_wait = flood_wait.map(|wait| cap.map_or(wait, |cap| wait.min(cap)));
        let ctx = RetryContext {
            request,
            error,
            fail_count: tally.failures,
            flood_count: tally.floods,
            slept_so_far: tally.slept,
            flood_wait,
            file_part,
            bot_api: self.is_bot_api(),
        };
        self.options.retry.0.should_retry(&ctx)
    }

    /// Whether requests go over the Bot API, which drops their `random_id`, so a message sent again is posted twice.
    /// Only `Session::detached` makes a session with DC 0: a connected one has its data center's id, and those of
    /// tests have 2. One that ends up with 0 anyway only misses a resend.
    fn is_bot_api(&self) -> bool {
        self.dc_id == 0
    }

    /// Whether the retry policy lets file parts retry timeouts and server errors on their own.
    pub(crate) fn retries_file_parts(&self) -> bool {
        self.options.retry.0.retries_file_parts()
    }

    /// The salt and clock offset the connection last learned, to save for the next start.
    pub fn salt(&self) -> Salt {
        let l = &self.learned;
        Salt { value: l.salt.load(Ordering::Relaxed), time_offset: l.time_offset.load(Ordering::Relaxed) }
    }

    /// Server time minus local time, in seconds, as the newest message from the server showed it.
    pub(crate) fn seen_offset(&self) -> i64 {
        self.learned.seen_offset.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn set_seen_offset(&self, offset: i64) {
        self.learned.seen_offset.store(offset, Ordering::Relaxed);
    }

    /// Waits up to the `request_timeout` the session was connected with. Dropping the future abandons the request.
    pub async fn invoke<R: RemoteCall>(&self, request: &R) -> Result<R::Return> {
        self.invoke_with_timeout(request, self.options.request_timeout).await
    }

    /// A request that times out is forgotten: the server is asked not to send its answer, and the connection
    /// carries on. A request with a string or bytes field of 16 MiB or more, or a body over 16 MiB, fails with
    /// `Error::InvalidArgument` before it is sent.
    pub async fn invoke_with_timeout<R: RemoteCall>(&self, request: &R, timeout: Duration) -> Result<R::Return> {
        let answer = self.send_bytes(R::NAME, request_bytes(request)?, timeout).await?;
        Ok(R::Return::from_bytes(&answer)?)
    }

    /// `invoke_with_timeout` for a request that is TL bytes already; it returns the answer's.
    pub(crate) async fn send_bytes(&self, name: &'static str, body: Vec<u8>, timeout: Duration) -> Answer {
        if body.len() > MAX_PACKET {
            return Err(Error::InvalidArgument("a request can't be over 16 MiB"));
        }
        let (answer, rx) = oneshot::channel();
        let request = Request { name, body, tag: crate::observe::current_tag(), answer };
        self.requests.send(request).map_err(|_| self.ended())?;
        let answer = tokio::time::timeout(timeout, rx).await.map_err(|_| Error::Timeout)?;
        answer.map_err(|_| self.ended())?
    }
}

pub(crate) struct WeakSession {
    requests: mpsc::WeakUnboundedSender<Request>,
    dc_id: i32,
    auth_key: [u8; 256],
    key_made: Option<tokio::time::Instant>,
    options: Arc<Options>,
    pfs: Option<Arc<[u8]>>,
    learned: Arc<Learned>,
    control: Arc<Control>,
}

impl WeakSession {
    pub(crate) fn upgrade(&self) -> Option<Session> {
        let requests = self.requests.upgrade().filter(|r| !r.is_closed())?;
        let (options, pfs, learned) = (self.options.clone(), self.pfs.clone(), self.learned.clone());
        let (dc_id, auth_key, key_made, control) = (self.dc_id, self.auth_key, self.key_made, self.control.clone());
        Some(Session { requests, dc_id, auth_key, key_made, options, pfs, learned, control })
    }
}

pub(crate) fn init_connection<X>(
    api_id: i32,
    options: &Options,
    query: X,
) -> functions::InvokeWithLayer<functions::InitConnection<X>> {
    let device = &options.device;
    let params = init_params(device);
    functions::InvokeWithLayer {
        layer: LAYER,
        query: functions::InitConnection {
            api_id,
            device_model: device.model.clone(),
            system_version: device.system_version.clone(),
            app_version: device.app_version.clone(),
            system_lang_code: device.system_lang_code.as_ref().unwrap_or(&device.lang_code).clone(),
            lang_pack: device.lang_pack.clone(),
            lang_code: device.lang_code.clone(),
            proxy: options.proxy.as_ref().and_then(Proxy::input_client_proxy),
            params,
            query,
        },
    }
}

/// What `initConnection.params` carries. A `tz_offset` replaces the same key of an object or is appended to it;
/// anything that isn't an object goes out as given, which `ClientBuilder` refuses to combine with a `tz_offset`.
fn init_params(device: &Device) -> Option<base::JSONValue> {
    let tz_offset = device.tz_offset.map(|offset| Json::Number(f64::from(offset)));
    match (device.params.as_ref(), tz_offset) {
        (None, None) => None,
        (None, Some(offset)) => Some(json_value(&Json::Object(vec![("tz_offset".into(), offset)]))),
        (Some(Json::Object(fields)), Some(offset)) => {
            let mut fields = fields.clone();
            match fields.iter_mut().find(|(key, _)| key == "tz_offset") {
                Some(field) => field.1 = offset,
                None => fields.push(("tz_offset".into(), offset)),
            }
            Some(json_value(&Json::Object(fields)))
        }
        (Some(params), _) => Some(json_value(params)),
    }
}

fn json_value(json: &Json) -> base::JSONValue {
    use base::JSONValue as J;
    match json {
        Json::Null => J::JsonNull,
        Json::Bool(value) => J::JsonBool(types::JsonBool { value: *value }),
        Json::Number(value) => J::JsonNumber(types::JsonNumber { value: *value }),
        Json::String(value) => J::JsonString(Box::new(types::JsonString { value: value.clone() })),
        Json::Array(items) => {
            J::JsonArray(Box::new(types::JsonArray { value: items.iter().map(json_value).collect() }))
        }
        Json::Object(fields) => {
            let field = |(key, value): &(String, Json)| {
                let entry = types::JsonObjectValue { key: key.clone(), value: json_value(value) };
                base::JSONObjectValue::JsonObjectValue(Box::new(entry))
            };
            J::JsonObject(Box::new(types::JsonObject { value: fields.iter().map(field).collect() }))
        }
    }
}

fn server_key(dc: Dc) -> PublicKey {
    #[cfg(test)]
    if dc.addr.ip().is_loopback() {
        return test_dc::public_key();
    }
    if dc.test { PublicKey::test() } else { PublicKey::production() }
}

async fn create_key(conn: &mut Connection, dc: Dc, key: &PublicKey, expires_in: Option<i32>) -> Result<auth::Created> {
    let timed_out = || std::io::Error::new(std::io::ErrorKind::TimedOut, "the key exchange timed out");
    tokio::time::timeout(KEY_EXCHANGE_TIMEOUT, auth::create(conn, dc, key, expires_in))
        .await
        .map_err(|_| timed_out())?
}

async fn handshake(
    dc: Dc,
    auth_key: Option<([u8; 256], Salt)>,
    cdn_key: Option<&PublicKey>,
    options: &Options,
) -> Result<(Connection, [u8; 256], Salt, bool)> {
    Ok(match auth_key {
        // A stored key brings no server time: the saved offset stands until the server confirms or corrects it.
        Some((key, salt)) => (Connection::connect(&dc, options).await?, key, salt, false),
        None => {
            let key = cdn_key.cloned().unwrap_or_else(|| server_key(dc));
            let mut attempt = 1;
            loop {
                let mut conn = Connection::connect(&dc, options).await?;
                match create_key(&mut conn, dc, &key, None).await {
                    Ok(c) => break (conn, c.auth_key, Salt { value: c.salt, time_offset: c.time_offset }, true),
                    Err(e) if attempt == HANDSHAKE_ATTEMPTS => return Err(e),
                    Err(_) => attempt += 1,
                }
            }
        }
    })
}

fn constructor_id(body: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(body.get(..4)?.try_into().unwrap()))
}

// The main connection gets updates; transfer ones are numbered per DC.
enum Role {
    Main(mpsc::Sender<Incoming>),
    Transfer(u32),
}

struct Pending {
    name: &'static str,
    body: Vec<u8>,
    tag: Option<u64>,
    answer: oneshot::Sender<Answer>,
    // Kept across re-sends, so the observer sees the whole wait.
    start: Instant,
    container: i64,
    // The server confirmed receipt; after a reconnect it re-sends the answer by itself.
    acked: bool,
    resent: u16,
}

struct Runner {
    dc: Dc,
    connection: u32,
    options: Arc<Options>,
    reader: Reader,
    writer: Writer,
    auth_key: [u8; 256],
    auth_key_id: [u8; 8],
    session_id: [u8; 8],
    learned: Arc<Learned>,
    msg_ids: MsgId,
    clock_synced: bool,
    server_msg_ids: ServerMsgIds,
    seq: SeqNo,
    pending: HashMap<i64, Pending>,
    checking: HashMap<i64, Vec<i64>>,
    recheck: Vec<i64>,
    queue: VecDeque<Pending>,
    service: VecDeque<(Vec<u8>, bool)>,
    acks: Vec<i64>,
    // Requests answered since the last one was taken in: their callers may each be about to send another.
    answered: usize,
    updates: Option<mpsc::Sender<Incoming>>,
    events: Arc<Events>,
    pfs: Option<Pfs>,
    control: Arc<Control>,
    // What `on_link` last reported for the main connection.
    link_up: bool,
    last_read: tokio::time::Instant,
    // When this connection came up.
    up_at: tokio::time::Instant,
    // When the first request since `last_read` went out: before it, the server had nothing to answer.
    asked: Option<tokio::time::Instant>,
    probed: bool,
    // Whether a packet that opened came on this connection.
    proven: bool,
    // The newest msg_id handed out before this connection; 0 on the first one.
    earlier: i64,
    // The local clock and the time since boot when the last packet was taken in: one that moved without the other was
    // set, by NTP or by hand.
    clock: (i64, Instant),
    bad_closes: BadCloses,
}

impl Runner {
    fn new(
        dc: Dc,
        options: Arc<Options>,
        conn: Connection,
        (auth_key, salt, clock_synced): ([u8; 256], Salt, bool),
        events: Arc<Events>,
        updates: Option<mpsc::Sender<Incoming>>,
    ) -> Runner {
        let (reader, writer) = conn.into_split();
        Runner {
            dc,
            connection: 0,
            options,
            reader,
            writer,
            auth_key,
            auth_key_id: mtproto::auth_key_id(&auth_key),
            session_id: random(),
            learned: Arc::new(Learned {
                salt: salt.value.into(),
                time_offset: salt.time_offset.into(),
                seen_offset: salt.time_offset.into(),
            }),
            msg_ids: MsgId::new(salt.time_offset),
            clock_synced,
            server_msg_ids: ServerMsgIds::default(),
            seq: SeqNo::default(),
            pending: HashMap::new(),
            checking: HashMap::new(),
            recheck: Vec::new(),
            queue: VecDeque::new(),
            service: VecDeque::new(),
            acks: Vec::new(),
            answered: 0,
            updates,
            events,
            pfs: None,
            control: Arc::new(Control { connected: AtomicBool::new(true), ..Control::default() }),
            link_up: true,
            last_read: tokio::time::Instant::now(),
            up_at: tokio::time::Instant::now(),
            asked: None,
            probed: false,
            proven: false,
            earlier: 0,
            clock: (internals::now(), Instant::now()),
            bad_closes: BadCloses::default(),
        }
    }

    async fn run(mut self, mut requests: mpsc::UnboundedReceiver<Request>) {
        let mut ping = tokio::time::interval(PING_EVERY);
        let mut tick = tokio::time::interval(TICK);
        let mut ack = tokio::time::interval(ACK_EVERY);
        // A reconnect may take hours; what it missed isn't made up for in a burst after it.
        for every in [&mut ping, &mut tick, &mut ack] {
            every.set_missed_tick_behavior(MissedTickBehavior::Delay);
        }
        // Set when the connection is dropped on purpose for a new temp key, which isn't a lost connection.
        let mut renewing = false;
        let mut restarting = false;
        let reason = loop {
            let step = tokio::select! {
                request = requests.recv() => match request {
                    // Queued, not sent, so the exit path fails it with Disconnected where the observer sees it.
                    Some(r) if self.control.closed() => {
                        self.enqueue(r);
                        break Error::Disconnected;
                    }
                    Some(r) => {
                        self.enqueue(r);
                        self.enqueue_sent(&mut requests);
                        // The tasks one packet of answers woke often send a request each: they go first, so one packet
                        // carries them all. After a single answer there is nobody to wait for.
                        if std::mem::take(&mut self.answered) > 1 {
                            tokio::task::yield_now().await;
                            self.enqueue_sent(&mut requests);
                        }
                        // Closed meanwhile: their callers are told they failed, so none may go out.
                        if self.control.closed() {
                            break Error::Disconnected;
                        }
                        self.flush().await
                    }
                    None => break Error::Disconnected,
                },
                packet = self.reader.recv() => match packet {
                    Ok(p) => self.handle_packet(p).await,
                    Err(e) => Err(e),
                },
                () = self.writer.control_ready() => self.writer.flush_control().await,
                _ = ping.tick() => self.ping().await,
                _ = tick.tick() => {
                    renewing = self.temp_key_expiring();
                    if renewing { Err(Error::Disconnected) } else { self.tick().await }
                }
                _ = ack.tick() => self.flush().await,
                () = self.control.wake.notified() => {
                    if self.control.closed() {
                        break Error::Disconnected;
                    }
                    restarting = self.control.take_restart();
                    if restarting { Err(Error::Disconnected) } else { Ok(()) }
                }
            };
            match step {
                Ok(()) => {}
                Err(e) if self.ends_session(&e) => break e,
                Err(_) => {
                    let (renewing, restarting) = (std::mem::take(&mut renewing), std::mem::take(&mut restarting));
                    // A server that takes the connection and then only refuses it (a -429, a close at once) isn't
                    // redialed at the first step forever either.
                    if !(renewing || restarting || self.proven || self.bad_closes.closed) {
                        self.bad_closes.record(tokio::time::Instant::now());
                    }
                    self.reconnect(&mut requests, renewing, restarting).await;
                    ping.reset();
                    // Reconnecting may have used up the close signal.
                    if self.control.closed() {
                        break Error::Disconnected;
                    }
                }
            }
        };
        let code = match reason {
            Error::Transport(code) => Some(code),
            _ => None,
        };
        // With every handle dropped (client gone, or replaced by a DC switch) nobody lost a connection.
        if self.control.closed() || !requests.is_closed() {
            self.link(false);
        }
        self.control.connected.store(false, Ordering::Release);
        // Before any request is answered and the channel closes, so whoever sees either finds the code too.
        if let Some(code) = code {
            self.control.end(code);
        }
        let queued = std::mem::take(&mut self.queue).into_iter().map(|p| (0, p));
        for (msg_id, p) in std::mem::take(&mut self.pending).into_iter().chain(queued) {
            // The code refuses what went out on this connection; one sent on an earlier connection may have run.
            let code = code.filter(|_| !(1..=self.earlier).contains(&msg_id));
            self.finish(msg_id, p, Err(code.map_or(Error::Disconnected, Error::Transport)));
        }
    }

    async fn reconnect(&mut self, requests: &mut mpsc::UnboundedReceiver<Request>, renewing: bool, restarting: bool) {
        let (control, options) = (Arc::clone(&self.control), Arc::clone(&self.options));
        let served = self.served();
        let mut delay = self.bad_closes.take_first_delay();
        let mut attempt = 0;
        self.control.dropped();
        // A session whose update receiver is gone (replaced by a DC switch, or dropped by a raw caller) still serves
        // its requests, so it reconnects like any other; only the dropped handles end it.
        while !requests.is_closed() && !self.control.closed() {
            attempt += 1;
            if !(renewing && attempt == 1) {
                self.link(false);
            }
            // A restart asked for during an outage is this attempt.
            self.control.take_restart();
            if !skips_backoff(renewing, restarting, attempt) {
                // Not at zero: a server that restarts drops every client at once.
                let wait = if served && attempt == 1 { delay / 10 } else { delay };
                let woken = async {
                    tokio::select! {
                        () = tokio::time::sleep(jitter(wait)) => {}
                        () = control.wake.notified() => {}
                    }
                };
                self.while_down(requests, woken).await;
                delay = (delay * 2).min(MAX_RECONNECT_DELAY);
                if self.control.closed() {
                    return;
                }
            }
            self.drop_abandoned();
            // Connecting and making a key take up to half a minute: a close ends them rather than waits them out.
            let dc = self.dc;
            let connecting = control.unless_closed(Connection::connect(&dc, &options));
            let Some(Ok(mut conn)) = self.while_down(requests, connecting).await else { continue };
            if self.temp_key_stale() {
                let server = server_key(self.dc);
                let making = control.unless_closed(create_key(&mut conn, dc, &server, Some(pfs::TEMP_KEY_LIFETIME)));
                let Some(Ok(key)) = self.while_down(requests, making).await else { continue };
                self.use_temp_key(key);
            }
            (self.reader, self.writer) = conn.into_split();
            self.earlier = self.msg_ids.last();
            self.writer.ids_above(self.earlier);
            self.heard();
            self.up_at = self.last_read;
            self.proven = false;
            if self.resend_pending().await.is_ok() {
                // Closed meanwhile: `run` ends the session, so it isn't reported as back. A close from here on waits
                // until the report is done. The hooks go first, so a listener closing on the event comes after them.
                let Some(_reporting) = control.reporting() else { return };
                self.control.came_up();
                if !(renewing && attempt == 1) {
                    self.events.reconnected();
                    self.link(true);
                    self.events.emit(ClientEvent::Reconnected { dc: self.dc.id, attempt });
                }
                self.request_difference();
                return;
            }
        }
    }

    /// Awaits `step` with no connection up. Requests go on coming meanwhile, and one that timed out gives its body
    /// back within a [`TICK`]: an outage may take hours, and the bodies would pile up in the channel until its end.
    async fn while_down<T>(
        &mut self,
        requests: &mut mpsc::UnboundedReceiver<Request>,
        step: impl Future<Output = T>,
    ) -> T {
        let mut step = std::pin::pin!(step);
        let mut sweep = tokio::time::interval(TICK);
        sweep.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                out = &mut step => return out,
                _ = sweep.tick() => {
                    while let Ok(request) = requests.try_recv() {
                        self.enqueue(request);
                    }
                    self.drop_abandoned();
                }
            }
        }
    }

    /// Only a main connection whose updates someone takes reports its link: not a file connection, and not a main
    /// one a DC switch replaced.
    fn link(&mut self, up: bool) {
        self.control.connected.store(up, Ordering::Release);
        if self.updates.as_ref().is_some_and(|u| !u.is_closed()) && up != self.link_up {
            self.link_up = up;
            self.events.link(up);
        }
    }

    /// Whether packets that open came for at least [`GOOD_LINK`] on this connection, and it wasn't closed for a bad
    /// one. Counted up to the last of them, so silence before a dead link is noticed doesn't count.
    fn served(&self) -> bool {
        !self.bad_closes.closed && self.last_read.saturating_duration_since(self.up_at) >= GOOD_LINK
    }

    fn heard(&mut self) {
        self.last_read = tokio::time::Instant::now();
        self.asked = None;
        self.probed = false;
    }

    async fn tick(&mut self) -> Result<()> {
        // A bind holds back the API requests queued behind it, so they wait on the server as much as sent ones.
        let waiting = !self.pending.is_empty() || (self.unbound() && !self.queue.is_empty());
        let mut silent = self.silence(waiting);
        let dead = |silent: Duration| silent > DEAD_AFTER || (waiting && silent > PROBE_DEAD_AFTER);
        if dead(silent) {
            // A blocked runtime or a write that took long leaves what the server sent meanwhile unread.
            if let Some(packet) = self.reader.recv_now().await {
                self.handle_packet(packet?).await?;
            }
            // One that doesn't open shows nothing, so the link may still be dead.
            silent = self.silence(waiting);
            if dead(silent) {
                return Err(Error::Disconnected);
            }
        }
        if waiting && silent > PROBE_AFTER && !self.probed {
            self.probed = true;
            self.queue_ping();
        }
        self.drop_abandoned();
        if self.service.is_empty() && !self.bind_due() { Ok(()) } else { self.flush().await }
    }

    /// How long the server has been silent, with a request `waiting` for it or not.
    fn silence(&self, waiting: bool) -> Duration {
        match self.updates {
            // A big packet on a slow link takes a while to come in, and only the whole of it can be opened: what is
            // here of it counts for the time it takes at MIN_RATE, so a trickle doesn't keep a dead link.
            Some(_) => {
                let coming = (self.last_read + self.reader.partial()).min(self.reader.last_byte());
                // A quiet spell before the first request isn't silence towards it. Later ones don't move this on, or
                // a client that keeps sending would keep a dead link.
                let asked = self.asked.filter(|_| waiting).unwrap_or(self.last_read);
                self.last_read.max(coming).max(asked).elapsed()
            }
            // The server answers a part only once the whole of it has arrived, which on a link at MIN_RATE is when
            // the bytes it isn't known to have got could have drained, and a big answer takes a while to come in;
            // so a transfer connection counts silence from the latest of those and of any byte read. It isn't
            // watched idle. A write of something new moves `drained_by` on; a bind sent again for want of an answer
            // doesn't, or under PFS with a request_timeout under PROBE_DEAD_AFTER it would keep a dead connection.
            None if waiting => {
                let heard = self.last_read.max(self.reader.last_byte()).max(self.writer.drained_by());
                tokio::time::Instant::now().saturating_duration_since(heard)
            }
            None => Duration::ZERO,
        }
    }

    fn request_difference(&self) {
        self.push(Incoming { updates: base::Updates::UpdatesTooLong, from_request: false });
    }

    fn deliver(&self, body: &[u8], from_request: bool) {
        if self.updates.is_none() {
            return;
        }
        match base::Updates::from_bytes(body) {
            Ok(updates) => self.push(Incoming { updates, from_request }),
            Err(e) if !from_request => self.skip(body, e),
            Err(_) => {}
        }
    }

    fn push(&self, incoming: Incoming) {
        let Some(tx) = &self.updates else { return };
        if let Err(mpsc::error::TrySendError::Full(incoming)) = tx.try_send(incoming) {
            self.events.drop_updates(&incoming.updates);
        }
    }

    fn skip(&self, body: &[u8], error: crate::raw::Error) {
        self.events.emit(match error {
            crate::raw::Error::UnexpectedConstructor { id } => ClientEvent::UnknownConstructor { id },
            _ => ClientEvent::UpdateParseFailed { constructor_id: constructor_id(body).unwrap_or(0), len: body.len() },
        });
    }

    // Re-sending a request the server already got runs it twice, so unacked ones get a msgs_state_req first.
    async fn resend_pending(&mut self) -> Result<()> {
        self.checking.clear();
        if self.unbound() {
            // A fresh temp key starts a new session that can't report on the old key's msg_ids, and
            // re-sending could run a request twice: the caller decides.
            for (msg_id, p) in std::mem::take(&mut self.pending) {
                self.finish(msg_id, p, Err(Error::Disconnected));
            }
        } else {
            // msg_ids grow with send order, and the server answers per id in the order asked: resends keep it.
            self.recheck = self.pending.keys().copied().collect();
            self.recheck.sort_unstable();
            self.check_state().await?;
        }
        self.ping().await
    }

    // Bypasses the outbox so we know the msg_id the answer will refer to.
    async fn check_state(&mut self) -> Result<()> {
        let recheck = std::mem::take(&mut self.recheck);
        for chunk in recheck.chunks(MAX_IDS) {
            let ids: Vec<i64> =
                chunk.iter().copied().filter(|id| self.pending.get(id).is_some_and(|p| !p.acked)).collect();
            if ids.is_empty() {
                continue;
            }
            let req = types::MsgsStateReq { msg_ids: ids };
            let (msg_id, seq_no) = (self.msg_ids.next(), self.seq.next(true));
            self.seal(msg_id, seq_no, &req.to_bytes());
            self.write_packet().await?;
            self.checking.insert(msg_id, req.msg_ids);
        }
        Ok(())
    }

    fn salt(&self) -> i64 {
        self.learned.salt.load(Ordering::Relaxed)
    }

    fn set_salt(&mut self, salt: i64) {
        self.learned.salt.store(salt, Ordering::Relaxed);
    }

    // A clock moved back takes the msg_ids back with it, above what the server may have taken in; the connection's
    // writer learns where they start again.
    fn set_time_offset(&mut self, time_offset: i64) {
        if let Some(after) = self.msg_ids.set_time_offset(time_offset) {
            self.writer.ids_above(after);
        }
        self.learned.time_offset.store(time_offset, Ordering::Relaxed);
    }

    /// Queues the requests already sent to this task, up to a container of them.
    fn enqueue_sent(&mut self, requests: &mut mpsc::UnboundedReceiver<Request>) {
        while self.queue.len() < MAX_CONTAINER_MSGS {
            let Ok(r) = requests.try_recv() else { break };
            self.enqueue(r);
        }
    }

    fn enqueue(&mut self, r: Request) {
        let Request { name, body, tag, answer } = r;
        let p = Pending { name, body, tag, answer, start: Instant::now(), container: 0, acked: false, resent: 0 };
        if p.answer.is_closed() {
            self.finish(0, p, Err(Error::Timeout));
        } else {
            self.queue.push_back(p);
        }
    }

    fn drop_abandoned(&mut self) {
        let gone: Vec<i64> = self.pending.iter().filter(|(_, p)| p.answer.is_closed()).map(|(&id, _)| id).collect();
        for req_msg_id in gone {
            if let Some(p) = self.pending.remove(&req_msg_id) {
                self.finish(req_msg_id, p, Err(Error::Timeout));
            }
            self.service.push_back((functions::RpcDropAnswer { req_msg_id }.to_bytes(), true));
        }
        self.drop_unsent();
    }

    /// Ends the queued requests whose caller gave up. They never went out, so they need no rpc_drop_answer.
    fn drop_unsent(&mut self) {
        if self.queue.iter().any(|p| p.answer.is_closed()) {
            let queue = std::mem::take(&mut self.queue);
            let (gone, queue): (VecDeque<_>, _) = queue.into_iter().partition(|p| p.answer.is_closed());
            self.queue = queue;
            for p in gone {
                self.finish(0, p, Err(Error::Timeout));
            }
        }
    }

    async fn ping(&mut self) -> Result<()> {
        self.queue_ping();
        self.flush().await
    }

    fn queue_ping(&mut self) {
        let ping = functions::PingDelayDisconnect { ping_id: i64::from_le_bytes(random()), disconnect_delay: 75 };
        self.service.push_back((ping.to_bytes(), true));
    }

    fn answer(&mut self, msg_id: i64, answer: Answer) {
        if let Some(p) = self.pending.remove(&msg_id) {
            self.answered += 1;
            self.finish(msg_id, p, answer);
        }
    }

    fn finish(&self, msg_id: i64, p: Pending, answer: Answer) {
        if let Some(Observer(observe)) = &self.options.observer {
            let timeout = Error::Timeout;
            let result = if p.answer.is_closed() { Err(&timeout) } else { answer.as_deref() };
            let call = Call {
                name: p.name,
                msg_id,
                request: &p.body,
                duration: p.start.elapsed(),
                result,
                dc: self.dc.id,
                connection: self.connection,
                resent: p.resent,
                tag: p.tag,
            };
            // A panicking observer would otherwise take the connection down with it.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| observe(&call)));
        }
        let _ = p.answer.send(answer);
    }

    fn take_sent(&mut self, msg_id: i64) -> Vec<(i64, Pending)> {
        if self.rebind_if_sent_as(msg_id) {
            return Vec::new();
        }
        if let Some(p) = self.pending.remove(&msg_id) {
            return vec![(msg_id, p)];
        }
        // In the order first sent, which resending keeps: messages show in a chat in the order the server gets them.
        let mut ids: Vec<i64> = self.pending.iter().filter(|(_, p)| p.container == msg_id).map(|(&id, _)| id).collect();
        ids.sort_unstable();
        ids.into_iter().filter_map(|id| Some((id, self.pending.remove(&id)?))).collect()
    }

    fn resend(&mut self, msg_id: i64) {
        if let Some(ids) = self.checking.remove(&msg_id) {
            self.recheck.extend(ids);
        }
        let sent = self.take_sent(msg_id);
        self.requeue(sent);
    }

    fn requeue(&mut self, sent: Vec<(i64, Pending)>) {
        self.queue.extend(sent.into_iter().map(|(_, p)| Pending { resent: p.resent.saturating_add(1), ..p }));
    }

    /// Handles `packet` and every whole one read along with it, then sends what they call for, so the acks and resends
    /// of one read share a packet.
    async fn handle_packet(&mut self, packet: Vec<u8>) -> Result<()> {
        let mut next = Some(packet);
        while let Some(packet) = next {
            self.take_packet(packet)?;
            next = self.reader.buffered()?;
        }
        self.check_state().await?;
        if self.acks.len() >= ACKS_THRESHOLD || !self.queue.is_empty() || !self.service.is_empty() {
            self.flush().await?;
        }
        Ok(())
    }

    fn take_packet(&mut self, mut packet: Vec<u8>) -> Result<()> {
        // A packet that fails decryption or the MTProto checks is discarded as the security guidelines say, and the
        // connection is closed: nothing on it can be trusted. `run` reconnects with backoff, resends the pending
        // requests and asks for the difference (`Runner::reconnect` -> `request_difference`). A frame too short to
        // hold an auth_key_id and msg_key (a stray non-error 4-byte frame) had no key tried on it: it is only dropped.
        // Only a packet that opens shows the link is alive: a dropped frame doesn't put off the probe or the close.
        let opened = mtproto::open(&mut packet, &self.auth_key, &self.auth_key_id, &self.session_id);
        let (msg_id, seq_no, at) = match opened {
            Ok(opened) => {
                self.heard();
                self.proven = true;
                opened
            }
            Err(mtproto::Error::TooShort) => {
                self.events.emit(ClientEvent::PacketDropped { reason: "shorter than an encrypted message's header" });
                return Ok(());
            }
            Err(_) => {
                self.bad_closes.record(tokio::time::Instant::now());
                self.events.emit(ClientEvent::PacketDropped { reason: "failed decryption or the MTProto checks" });
                return Err(Error::Disconnected);
            }
        };
        let body = &packet[at.clone()];
        // Every msg_id the packet carries, its own and those of a container's messages, is checked against the ids
        // taken in before the packet, and all are recorded once it is handled: taking one in sooner could lift a full
        // id set's floor over another and drop that one as a replay. Each drop is reported, and still made.
        if !self.unseen(msg_id, body) {
            self.refuse(msg_id, seq_no);
            return Ok(());
        }
        let mut inner = Vec::new();
        if constructor_id(body) == Some(msg_container::ID) {
            match msg_container::parse(body) {
                // A container is made after the messages it carries, so each of them has a lower msg_id.
                Ok(messages) if messages.iter().any(|m| m.msg_id >= msg_id) => {
                    self.events.emit(ClientEvent::PacketDropped { reason: "msg_container holds a newer msg_id" });
                    return Ok(());
                }
                Ok(messages) => {
                    let mut fresh = Vec::with_capacity(messages.len());
                    // Nearly always the ids rise, and one above all before it can't be among them.
                    let mut newest = i64::MIN;
                    for m in messages {
                        // A msg_id the container already carried is a replay too.
                        let repeated = m.msg_id <= newest && inner.contains(&m.msg_id);
                        if !repeated && self.unseen(m.msg_id, m.body) {
                            newest = newest.max(m.msg_id);
                            inner.push(m.msg_id);
                            fresh.push(m);
                        } else {
                            self.refuse(m.msg_id, m.seq_no);
                        }
                    }
                    for m in fresh {
                        self.handle_message(m.msg_id, m.seq_no, m.body);
                    }
                }
                Err(_) => self.events.emit(ClientEvent::PacketDropped { reason: "bad msg_container" }),
            }
        } else if let (Some(RPC_RESULT), Some(req_msg_id)) = (constructor_id(body), answered_id(body)) {
            self.take_in(msg_id, seq_no, body);
            // The answer moves down in the packet's own buffer: a file part isn't copied into a second one.
            packet.truncate(at.end);
            packet.drain(..at.start + RESULT_AT);
            self.handle_answer(req_msg_id, packet);
        } else {
            self.handle_message(msg_id, seq_no, body);
        }
        self.remember(msg_id, &inner);
        self.bind_failure().map_or(Ok(()), Err)
    }

    /// Drops a message whose msg_id didn't pass. One taken in before is acknowledged again, as the server sends it
    /// again only for want of an ack: the first went out in a packet that was lost, or refused for its salt.
    fn refuse(&mut self, msg_id: i64, seq_no: i32) {
        self.events.emit(ClientEvent::PacketDropped { reason: "msg_id seen before, even or outside the time window" });
        if seq_no % 2 == 1 && self.server_msg_ids.contains(msg_id) && !self.acks.contains(&msg_id) {
            self.acks.push(msg_id);
        }
    }

    // One message's whole check, as `handle_packet` runs it on a packet that isn't a container.
    #[cfg(test)]
    fn fresh(&mut self, msg_id: i64, body: &[u8]) -> bool {
        let fresh = self.unseen(msg_id, body);
        if fresh {
            self.remember(msg_id, &[]);
        }
        fresh
    }

    // Server msg_ids must be odd, recent and never seen before; anything else is dropped as a
    // possible replay. The time window waits for a measured clock offset, and clock-sync
    // notifications skip it, since a wrong clock is exactly what they fix. Nothing is recorded here: `remember` does
    // that once the packet is handled.
    fn unseen(&mut self, msg_id: i64, body: &[u8]) -> bool {
        let (now, corrected) = self.window(msg_id, body);
        let unseen = msg_id % 2 != 0 && self.server_msg_ids.would_accept(msg_id, now);
        // Only a message that passed moves the clock: a replay changes nothing.
        if let (true, Some(offset)) = (unseen, corrected) {
            self.set_time_offset(offset);
            self.clock = (internals::now(), Instant::now());
        }
        unseen
    }

    // Takes in a packet's msg_id and those of the container messages it carried, all of which passed `unseen`. The
    // time window isn't checked again: a clock fix the packet carried may have moved it since.
    fn remember(&mut self, msg_id: i64, inner: &[i64]) {
        self.server_msg_ids.record(inner.iter().copied().chain([msg_id]));
        self.read_clock(msg_id);
    }

    // The time a msg_id is checked against, or None while the window is off for this message; and the clock offset
    // that time was read with, if it isn't the one we hold.
    fn window(&mut self, msg_id: i64, body: &[u8]) -> (Option<i64>, Option<i64>) {
        let (now, offset) = (internals::now(), self.msg_ids.time_offset);
        let mut corrected = None;
        if ServerMsgIds::in_window(msg_id, now + offset) {
            self.clock_synced = true;
        } else if self.clock_synced {
            // The local clock may have been set back since the last packet, which leaves the offset short by as much:
            // every message would be refused, and the server corrects us only once it finds our msg_ids too old. The
            // time since boot tells by how much, and the message still has to be in the window that gives. A clock
            // that went ahead isn't corrected here: a suspend looks the same, as it stops the time since boot, and
            // leaves the offset right.
            let step = now - self.clock.0 - self.clock.1.elapsed().as_secs() as i64;
            let set_back = step <= -internals::MAX_AHEAD && ServerMsgIds::in_window(msg_id, now + offset - step);
            corrected = set_back.then_some(offset - step);
        }
        let checked = self.clock_synced && constructor_id(body) != Some(BAD_MSG_NOTIFICATION);
        (checked.then_some(now + corrected.unwrap_or(offset)), corrected)
    }

    fn read_clock(&mut self, msg_id: i64) {
        let now = internals::now();
        // Its upper half is when the server sent it, in Unix seconds.
        self.learned.seen_offset.store((msg_id >> 32) - now, Ordering::Relaxed);
        self.clock = (now, Instant::now());
    }

    /// Records a message and notes the ack it asks for.
    fn take_in(&mut self, msg_id: i64, seq_no: i32, body: &[u8]) {
        if let Some(Err(error)) = self.options.record.as_ref().map(|r| r.record(false, msg_id, body)) {
            self.events.emit(ClientEvent::RecordingFailed { error: Arc::new(error) });
        }
        if seq_no % 2 == 1 {
            self.acks.push(msg_id);
        }
    }

    fn handle_message(&mut self, msg_id: i64, seq_no: i32, body: &[u8]) {
        self.take_in(msg_id, seq_no, body);
        let unpacked;
        let body = if constructor_id(body) == Some(gzip_packed::ID) {
            let Ok(b) = gzip_packed::unpack(body) else {
                return self.events.emit(ClientEvent::PacketDropped { reason: "bad gzip_packed" });
            };
            unpacked = b;
            &unpacked[..]
        } else {
            body
        };

        match constructor_id(body) {
            Some(RPC_RESULT) => self.handle_rpc_result(body),
            Some(BAD_SERVER_SALT | BAD_MSG_NOTIFICATION) => self.handle_bad_msg(msg_id, body),
            Some(NEW_SESSION_CREATED) => self.handle_new_session(body),
            Some(MSGS_ACK) => self.handle_msgs_ack(body),
            Some(PONG) => {
                if let Ok(base::Pong::Pong(p)) = base::Pong::from_bytes(body) {
                    self.writer.arrived(p.msg_id);
                    self.answer(p.msg_id, Ok(body.to_vec()));
                }
            }
            Some(MSGS_STATE_REQ) => self.handle_state_req(msg_id, body),
            Some(MSGS_STATE_INFO) => self.handle_state_info(body),
            Some(MSG_RESEND_REQ) => self.handle_resend_req(msg_id, body),
            Some(MSGS_ALL_INFO) => self.handle_all_info(body),
            Some(MSG_DETAILED_INFO | MSG_NEW_DETAILED_INFO) => self.handle_detailed_info(body),
            _ => self.deliver(body, false),
        }
    }

    fn handle_rpc_result(&mut self, body: &[u8]) {
        if let Some(req_msg_id) = answered_id(body) {
            self.handle_answer(req_msg_id, body[RESULT_AT..].to_vec());
        }
    }

    fn handle_answer(&mut self, req_msg_id: i64, mut result: Vec<u8>) {
        // Answered, so the server got the request: and, as this stream is in order, all written before it.
        self.writer.arrived(req_msg_id);
        if constructor_id(&result) == Some(gzip_packed::ID) {
            match gzip_packed::unpack(&result) {
                Ok(r) => result = r,
                Err(e) => {
                    if let Some(answer) = self.bind_answered(req_msg_id, Err(e.into())) {
                        self.answer(req_msg_id, answer);
                    }
                    return;
                }
            }
        }
        let answer = if constructor_id(&result) == Some(RPC_ERROR) {
            match base::RpcError::from_bytes(&result) {
                Ok(base::RpcError::RpcError(e)) => {
                    Err(Error::Rpc(RpcError::parse(e.error_code, &String::from_utf8_lossy(&e.error_message))))
                }
                Err(e) => Err(e.into()),
            }
        } else {
            self.deliver(&result, true);
            Ok(result)
        };
        if let Some(answer) = self.bind_answered(req_msg_id, answer) {
            self.answer(req_msg_id, answer);
        }
    }
}

/// Where the result starts in an rpc_result, after the constructor and the msg_id it answers.
const RESULT_AT: usize = 12;

/// The msg_id of the request an rpc_result answers.
fn answered_id(rpc_result: &[u8]) -> Option<i64> {
    rpc_result.get(4..RESULT_AT).map(|b| i64::from_le_bytes(b.try_into().unwrap()))
}

/// A key renewal or a restart reconnects at once; every other attempt waits out its backoff first.
fn skips_backoff(renewing: bool, restarting: bool, attempt: u32) -> bool {
    (renewing || restarting) && attempt == 1
}

/// The connections closed on a packet that failed its checks, or lost before a good one came, each less than
/// [`BAD_CLOSE_WINDOW`] after the one before.
#[derive(Default)]
struct BadCloses {
    count: u32,
    last: Option<tokio::time::Instant>,
    // The connection was just closed for that, and the reconnect for it hasn't started.
    closed: bool,
}

impl BadCloses {
    fn record(&mut self, now: tokio::time::Instant) {
        let recent = self.last.is_some_and(|at| now.saturating_duration_since(at) < BAD_CLOSE_WINDOW);
        self.count = if recent { self.count.saturating_add(1) } else { 1 };
        self.last = Some(now);
        self.closed = true;
    }

    /// The first backoff of a reconnect. After a close on a bad packet it is doubled for each recent one before, so
    /// a connection that gets a bad packet every time it comes up isn't redialed at the first step forever; any
    /// other reconnect (a lost link, a key renewal) starts at the first step.
    fn take_first_delay(&mut self) -> Duration {
        if !std::mem::take(&mut self.closed) {
            return RECONNECT_DELAY;
        }
        let doublings = self.count.saturating_sub(1).min(6);
        RECONNECT_DELAY.saturating_mul(1 << doublings).min(MAX_RECONNECT_DELAY)
    }
}

/// Somewhere in the upper half of `delay`, so clients cut off together don't all come back at once.
fn jitter(delay: Duration) -> Duration {
    let half = delay / 2;
    half + half.mul_f64(f64::from(u32::from_le_bytes(random())) / f64::from(u32::MAX))
}

#[cfg(test)]
mod device_tests {
    use super::init_connection;
    use crate::connection::{Device, Options};
    use crate::raw::{base, functions, types};
    use crate::types::Json;

    #[test]
    fn init_connection_sends_the_device_options() {
        let mut options = Options::default();
        options.device.lang_code = "de".into();
        let sent = init_connection(1, &options, functions::help::GetConfig {}).query;
        assert_eq!((sent.lang_pack.as_str(), sent.system_lang_code.as_str()), ("", "de"));
        assert_eq!(sent.params, None);

        options.device.lang_pack = "android".into();
        options.device.system_lang_code = Some("fr".into());
        options.device.tz_offset = Some(-3600);
        let sent = init_connection(1, &options, functions::help::GetConfig {}).query;
        assert_eq!((sent.lang_pack.as_str(), sent.system_lang_code.as_str()), ("android", "fr"));
        assert_eq!(sent.lang_code, "de");
        let value = base::JSONValue::JsonNumber(types::JsonNumber { value: -3600.0 });
        let entry = types::JsonObjectValue { key: "tz_offset".into(), value };
        let entries = vec![base::JSONObjectValue::JsonObjectValue(Box::new(entry))];
        assert_eq!(sent.params, Some(base::JSONValue::JsonObject(Box::new(types::JsonObject { value: entries }))));
    }

    fn sent_params(set: impl FnOnce(&mut Device)) -> Option<Json> {
        let mut options = Options::default();
        set(&mut options.device);
        init_connection(1, &options, functions::help::GetConfig {}).query.params.map(Json::parse)
    }

    fn object(fields: &[(&str, Json)]) -> Json {
        Json::Object(fields.iter().map(|(key, value)| (key.to_string(), value.clone())).collect())
    }

    #[test]
    fn custom_params_reach_init_connection() {
        let list = Json::Array(vec![Json::Bool(true), Json::Null, Json::String("x".into()), Json::Number(-1.5)]);
        let params = object(&[("nested", object(&[("list", list)])), ("flag", Json::Bool(false))]);
        assert_eq!(sent_params(|d| d.params = Some(params.clone())), Some(params));
    }

    #[test]
    fn tz_offset_replaces_the_params_key() {
        let one = ("a", Json::Number(1.0));
        let old = object(&[one.clone(), ("tz_offset", Json::String("old".into()))]);
        let replaced = sent_params(|d| (d.params, d.tz_offset) = (Some(old), Some(60)));
        assert_eq!(replaced, Some(object(&[one.clone(), ("tz_offset", Json::Number(60.0))])));

        let absent = object(std::slice::from_ref(&one));
        let appended = sent_params(|d| (d.params, d.tz_offset) = (Some(absent), Some(-5)));
        assert_eq!(appended, Some(object(&[one, ("tz_offset", Json::Number(-5.0))])));

        let given = sent_params(|d| (d.params, d.tz_offset) = (Some(Json::Null), Some(1)));
        assert_eq!(given, Some(Json::Null));
    }
}
