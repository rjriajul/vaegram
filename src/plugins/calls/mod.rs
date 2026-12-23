//! Phone calls between two users: places, takes and ends them, agrees on the key that encrypts them, and carries the
//! signaling between the two sides. **It has no audio or video.** The app brings a media engine of its own and gives
//! it what [`CallEvent::Ready`] holds: the key, the servers to connect through and the protocol version.
//!
//! ```no_run
//! use vaegram::plugins::{Call, CallEvent, Calls};
//! use vaegram::prelude::*;
//!
//! async fn talk(call: Call) -> Result<()> {
//!     while let Some(event) = call.recv().await {
//!         match event {
//!             // Start your media engine with `ready.key`, `ready.connections` and `ready.library_versions`, and send
//!             // what it signals with `call.send_signaling(packet)`.
//!             CallEvent::Ready(ready) => println!("compare these: {}", ready.emoji.join(" ")),
//!             // Hand the packet to your media engine.
//!             CallEvent::Signaling(packet) => println!("{} bytes of signaling", packet.len()),
//!             CallEvent::Ended(end) => println!("over: {end:?}"),
//!             _ => {}
//!         }
//!     }
//!     Ok(())
//! }
//!
//! # async fn f(client: &Client) -> Result<()> {
//! let calls = Calls::new().library_versions(["9.0.0", "8.0.0"]).on_incoming(|call| async move {
//!     call.accept().await?;
//!     talk(call).await
//! });
//! let phone = calls.handle();
//! client.plugin(calls)?;
//!
//! // While `client.run()` is going:
//! talk(phone.call("a_friend").await?).await?;
//! # Ok(()) }
//! ```
//!
//! # The key
//!
//! Every check of Telegram's [call encryption](https://core.telegram.org/api/end-to-end/video-calls) is made: the
//! prime and the generator, the range of both halves of the key, the caller's commitment to its half, and the key's
//! fingerprint. A call that fails one ends with [`CallEnd::Security`] and never becomes ready. The checks can't tell
//! who is on the other side: for that, the two people compare the four [emoji](Call::emoji).
//!
//! # Limits
//!
//! - Only a user account can call. For a bot, [`Client::plugin`](crate::Client::plugin) fails.
//! - `run` has to be going, since the other side's answers come as updates. [`stop`](crate::Client::stop) hangs up
//!   every call at once, one still being placed included, and so does a connection lost for good; `run` then waits at
//!   most 5 seconds for Telegram to hear of it. Dropping the future of `run`, as `select!` does, hangs up nothing:
//!   use `stop`.
//! - The time to pick up and to agree on the key is what Telegram's config says. Once a call is ready, the media engine
//!   watches the connection: hang up when it loses it.
//! - An incoming call is reported to Telegram as ringing, so other callers find this account busy until it ends. Without
//!   [`Calls::on_incoming`], incoming calls are left to the account's other devices.
//! - At most 64 calls at once. Past that, an incoming call is left to ring, and placing one fails.
//! - When the connection fails while a call is being placed, Telegram may be ringing the user although `call` failed.
//!   The plugin hangs that call up once an update tells of it. For as long as a call rings, it could take a call the
//!   account places to the same user from another device for that one.
//! - Calls live in memory: a restart loses them.
//! - Calls start as voice calls, and can't move to a group call.

mod call;
mod dh;
mod emoji;

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::Duration;

use tokio::runtime::Handle;
use tokio::sync::{Notify, OnceCell, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use self::call::Line;
pub use self::call::{Call, CallConnection, CallEnd, CallEvent, CallKey, CallReady, CallState};
use self::dh::{Group, Half};
use super::{Plugin, Setup};
use crate::Client;
use crate::client::Inner;
use crate::crypto::{random, sha256};
use crate::dispatcher::router::run_reported;
use crate::enums::PhoneCallDiscardReason;
use crate::errors::{Error, Result};
use crate::handlers::{Callback, UpdateKind, callback};
use crate::raw::{base, functions, types};
use crate::types::{PeerRef, RawUpdate};
use crate::utils::input_user;

/// The most calls at once, those being placed included.
const MAX_CALLS: usize = 64;
/// The most updates kept about calls whose `phone.requestCall` hasn't been answered yet.
const MAX_EARLY: usize = 32;
/// How long a client that stops waits for Telegram to hear that its calls are over.
const STOP_WAIT: Duration = Duration::from_secs(5);
/// The media protocol versions offered unless the app names its engine's.
const LIBRARY_VERSIONS: [&str; 4] = ["13.0.0", "12.0.0", "9.0.0", "8.0.0"];

/// The plugin for phone calls of a user account. The [module docs](self) have an example.
#[must_use = "a plugin does nothing until it is given to `Client::plugin`"]
pub struct Calls {
    handle: CallsHandle,
    library_versions: Vec<String>,
    on_incoming: Option<Callback<Call>>,
}

impl Default for Calls {
    fn default() -> Self {
        Calls::new()
    }
}

impl fmt::Debug for Calls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Calls")
            .field("library_versions", &self.library_versions)
            .field("on_incoming", &self.on_incoming.is_some())
            .finish_non_exhaustive()
    }
}

impl Calls {
    /// Calls placed through the [`handle`](Self::handle), with incoming ones left to the account's other devices.
    pub fn new() -> Self {
        let shared = Shared {
            installed: OnceLock::new(),
            timeouts: OnceCell::new(),
            book: Mutex::default(),
            idle: Notify::new(),
        };
        Calls {
            handle: CallsHandle(Arc::new(shared)),
            library_versions: LIBRARY_VERSIONS.map(String::from).into(),
            on_incoming: None,
        }
    }

    /// Runs `f` for each incoming call, on a task of its own, so it may take as long as the call. The call rings until
    /// `f` accepts or declines it or the time to answer is up. When `f` returns an `Err` or panics, the call is hung
    /// up, and the `Err` goes to [`on_error`](crate::Client::on_error).
    pub fn on_incoming<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(Call) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.on_incoming = Some(callback(f));
        self
    }

    /// The protocol versions the app's media engine supports, the preferred one first, as the engine lists them.
    /// Telegram picks one that both sides have. 13.0.0, 12.0.0, 9.0.0 and 8.0.0 unless set: set it when your engine's
    /// differ, or the two sides can't hear each other.
    pub fn library_versions(mut self, versions: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.library_versions = versions.into_iter().map(Into::into).collect();
        self
    }

    /// What places calls. Handlers can take it as a [`Dep<CallsHandle>`](crate::handlers::Dep) instead.
    pub fn handle(&self) -> CallsHandle {
        self.handle.clone()
    }
}

impl Plugin for Calls {
    fn name(&self) -> &str {
        "calls"
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        refuse_bot(setup.client())?;
        if self.library_versions.is_empty() || self.library_versions.iter().any(String::is_empty) {
            return Err(Error::InvalidArgument(
                "Calls::library_versions needs at least one version, none of them empty",
            ));
        }
        let Calls { handle, library_versions, on_incoming } = self;
        // Weak: the client keeps the handle, so a clone of it in there would never be dropped.
        let client = Arc::downgrade(&setup.client().0);
        handle.0.installed.get_or_init(|| Installed { client, library_versions });

        setup.provide(handle.clone());
        // As soon as the client is told to stop: `run` waits for the running handlers before the hook below, and one of
        // them may be waiting for its call to end.
        let stopping = handle.clone();
        setup.background(move |client| {
            let calls = stopping.clone();
            async move {
                let mut stop = client.0.stop.subscribe();
                // The guard `wait_for` returns isn't Send, so it is dropped before awaiting anything else.
                async { drop(stop.wait_for(|stopped| *stopped).await) }.await;
                calls.hang_up_all().await;
            }
        });
        // For a lost connection, and to wait for what is still on its way.
        let stopped = handle.clone();
        setup.on_stop(move |_| {
            let calls = stopped.clone();
            async move {
                calls.hang_up_all().await;
                Ok(())
            }
        });
        // The state changes here, not in the future, since raw handlers are called in the order updates came.
        setup.on_raw_update(move |client, update: RawUpdate| {
            match update.update {
                base::Update::UpdatePhoneCall(u) => match u.phone_call {
                    base::PhoneCall::PhoneCallRequested(call) => {
                        if let Some(on_incoming) = &on_incoming {
                            handle.incoming(client, *call, on_incoming.clone());
                        }
                    }
                    call => handle.update(call),
                },
                base::Update::UpdatePhoneCallSignalingData(u) => {
                    let line = handle.0.book().calls.get(&u.phone_call_id).cloned();
                    if let Some(line) = line {
                        line.signaling(u.data);
                    }
                }
                _ => {}
            }
            std::future::ready(Ok(()))
        });
        Ok(())
    }
}

fn refuse_bot(client: &Client) -> Result<()> {
    if client.0.me.lock().unwrap_or_else(PoisonError::into_inner).is_bot {
        return Err(Error::InvalidArgument("a bot account can't make or take phone calls: log in as a user"));
    }
    Ok(())
}

/// Places calls: [`Calls::handle`], or a [`Dep`](crate::handlers::Dep) in handlers. Clones are the same.
#[derive(Clone)]
pub struct CallsHandle(Arc<Shared>);

impl fmt::Debug for CallsHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallsHandle").finish_non_exhaustive()
    }
}

struct Shared {
    installed: OnceLock<Installed>,
    timeouts: OnceCell<Timeouts>,
    book: Mutex<Book>,
    /// Fires when `Book::busy` is back at 0.
    idle: Notify,
}

struct Installed {
    client: Weak<Inner>,
    library_versions: Vec<String>,
}

#[derive(Default)]
struct Book {
    /// The calls that haven't ended, by id.
    calls: HashMap<i64, Arc<Line>>,
    /// How many `phone.requestCall` are out. A call's id comes with the answer, and an update about the call can
    /// overtake it.
    placing: usize,
    /// Those updates, oldest first.
    early: VecDeque<base::PhoneCall>,
    /// The users of `phone.requestCall`s whose answer never came, and how long the call may ring if Telegram placed it
    /// all the same.
    lost: VecDeque<(i64, Instant)>,
    /// How many `phone.requestCall` and `phone.discardCall` are out, for a client that stops to wait for.
    busy: usize,
    /// How often the client stopped: a call whose placing began before the last time isn't wanted any more.
    stops: u64,
}

/// One `phone.requestCall` that is out.
struct Placing {
    calls: CallsHandle,
    // Goes last, once the updates kept for this one are dealt with.
    _busy: Busy,
}

impl Drop for Placing {
    fn drop(&mut self) {
        let early = {
            let mut book = self.calls.0.book();
            book.placing -= 1;
            if book.placing > 0 {
                return;
            }
            std::mem::take(&mut book.early)
        };
        // As for `HangUp`: a runtime that shuts down drops this too.
        if Handle::try_current().is_ok() {
            early.iter().for_each(|call| self.calls.unknown(call));
        }
    }
}

/// One request a client that stops waits for.
struct Busy(Arc<Shared>);

impl Busy {
    fn new(shared: &Arc<Shared>) -> Busy {
        shared.book().busy += 1;
        Busy(shared.clone())
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        let mut book = self.0.book();
        book.busy -= 1;
        if book.busy == 0 {
            self.0.idle.notify_waiters();
        }
    }
}

/// A call on its way to someone who will own it; dropped before it got there, it hangs up.
struct HangUp(Option<Call>);

impl HangUp {
    /// The call has its owner.
    fn keep(mut self) -> Option<Call> {
        self.0.take()
    }
}

impl Drop for HangUp {
    fn drop(&mut self) {
        // Without a runtime the client is gone too.
        if let (Some(call), Ok(_)) = (self.0.take(), Handle::try_current()) {
            call.end_now();
        }
    }
}

impl Shared {
    fn book(&self) -> MutexGuard<'_, Book> {
        self.book.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// How long each step of a call may take, from `help.getConfig`.
#[derive(Clone, Copy)]
struct Timeouts {
    /// For a device of the other side to get the call.
    receive: Duration,
    /// For someone to answer.
    ring: Duration,
    /// For the key, and then for the media engine, to connect.
    connect: Duration,
    /// Between two packets of the media engine.
    packet: Duration,
}

/// What Telegram's apps use until they have the config.
impl Default for Timeouts {
    fn default() -> Self {
        let [receive, ring, connect, packet] = [20, 90, 30, 10].map(Duration::from_secs);
        Timeouts { receive, ring, connect, packet }
    }
}

impl CallsHandle {
    /// Calls `user` and returns once Telegram took the call; [`Call::recv`] then tells how it goes. A future dropped
    /// before it returned the call hangs up.
    ///
    /// Fails with [`Error::InvalidArgument`] for a bot account or before the plugin is installed, with
    /// [`Error::Security`] when the numbers Telegram sent for the key don't pass, and with Telegram's own errors, such
    /// as `USER_PRIVACY_RESTRICTED` for a user who doesn't take calls from this account. A client that stops meanwhile
    /// gives [`Error::Disconnected`].
    pub async fn call(&self, user: impl Into<PeerRef>) -> Result<Call> {
        let (calls, user) = (self.clone(), user.into());
        let (done, placed) = oneshot::channel();
        tokio::spawn(async move {
            // Guarded: when nobody waits for the call any more, or stops waiting before reading it, nobody else could
            // end it.
            let placed = calls.place(&user, &done).await;
            let _ = done.send(placed.map(|call| HangUp(Some(call))));
        });
        placed.await.unwrap_or(Err(Error::Disconnected))?.keep().ok_or(Error::Disconnected)
    }

    /// Places the call unless `wanted` closed before Telegram was asked to.
    async fn place(&self, user: &PeerRef, wanted: &oneshot::Sender<Result<HangUp>>) -> Result<Call> {
        let client = self.client()?;
        refuse_bot(&client)?;
        client.require_updates()?;
        let stops = self.0.book().stops;
        // A call placed now would come after the hang-ups.
        if *client.0.stop.borrow() {
            return Err(Error::Disconnected);
        }
        let (callee, peer) = client.resolve(user).await?;
        let user_id = input_user(peer).ok_or(Error::PeerNotFound(callee))?;
        let half = Half::new(dh_group(&client).await?)?;
        let receive = self.timeouts(&client).await.receive;
        let request = functions::phone::RequestCall {
            video: false,
            user_id,
            random_id: i32::from_le_bytes(random()),
            g_a_hash: sha256(&[half.public()]).to_vec(),
            protocol: self.protocol(),
        };

        let busy = Busy::new(&self.0);
        let placing = {
            let mut book = self.0.book();
            if book.stops != stops || wanted.is_closed() {
                return Err(Error::Disconnected);
            }
            if book.calls.len() + book.placing >= MAX_CALLS {
                return Err(Error::InvalidArgument("too many calls at once: end some before placing another"));
            }
            book.placing += 1;
            Placing { calls: self.clone(), _busy: busy }
        };
        let answer = client.invoke(&request).await;
        if answer.as_ref().is_err_and(|e| e.rpc().is_none()) {
            // Only the answer may be lost. Telegram then rings the user, and its updates about the call show it.
            let mut book = self.0.book();
            if book.lost.len() >= MAX_CALLS {
                book.lost.pop_front();
            }
            book.lost.push_back((callee, Instant::now() + self.known_timeouts().ring));
        }
        let base::phone::PhoneCall::PhoneCall(answer) = answer?;
        let base::PhoneCall::PhoneCallWaiting(waiting) = answer.phone_call else {
            return Err(Error::Unexpected("phone.requestCall sent no waiting call"));
        };
        let line = Arc::new(Line::placed(&waiting, half));
        let missed = base::PhoneCallDiscardReason::PhoneCallDiscardReasonMissed;
        let early = {
            let mut book = self.0.book();
            if book.calls.contains_key(&line.id) {
                return Err(Error::Unexpected("phone.requestCall sent the id of a call that is still going"));
            }
            if line.user_id != callee {
                Err(Error::Unexpected("phone.requestCall sent a call to someone else"))
            } else if book.stops != stops {
                Err(Error::Disconnected)
            } else {
                book.calls.insert(line.id, line.clone());
                let (early, others): (VecDeque<_>, VecDeque<_>) =
                    std::mem::take(&mut book.early).into_iter().partition(|c| id_of(c) == line.id);
                book.early = others;
                Ok(early)
            }
        };
        let early = match early {
            Ok(early) => early,
            Err(error) => {
                self.finish(&line, None, CallEnd::HungUp, missed);
                return Err(error);
            }
        };
        drop(placing);
        self.end_after(&line, CallState::Calling, receive, missed);
        self.update(base::PhoneCall::PhoneCallWaiting(waiting));
        early.into_iter().for_each(|call| self.update(call));
        Ok(Call { calls: self.clone(), line })
    }

    fn client(&self) -> Result<Client> {
        let installed = self.0.installed.get();
        let installed = installed.ok_or(Error::InvalidArgument("give `Calls` to Client::plugin before calling"))?;
        installed.client.upgrade().map(|inner| Client(inner, None)).ok_or(Error::Disconnected)
    }

    /// What this side offers in each request of the key agreement. Only the versions matter today; the rest are the
    /// fixed values <https://core.telegram.org/api/calls#populating-phonecallprotocol> gives.
    fn protocol(&self) -> base::PhoneCallProtocol {
        let library_versions = self.0.installed.get().map(|i| i.library_versions.clone()).unwrap_or_default();
        base::PhoneCallProtocol::PhoneCallProtocol(Box::new(types::PhoneCallProtocol {
            udp_p2p: true,
            udp_reflector: true,
            min_layer: 65,
            max_layer: 92,
            library_versions,
        }))
    }

    /// The config's timeouts, asked for once; the defaults while it can't be had.
    async fn timeouts(&self, client: &Client) -> Timeouts {
        let fetch = || async {
            let base::Config::Config(config) = client.invoke(&functions::help::GetConfig {}).await?;
            let ms = |ms: i32| Duration::from_millis(u64::try_from(ms).unwrap_or(0));
            Ok::<_, Error>(Timeouts {
                receive: ms(config.call_receive_timeout_ms),
                ring: ms(config.call_ring_timeout_ms),
                connect: ms(config.call_connect_timeout_ms),
                packet: ms(config.call_packet_timeout_ms),
            })
        };
        self.0.timeouts.get_or_try_init(fetch).await.copied().unwrap_or_default()
    }

    /// [`timeouts`](Self::timeouts) where nothing can wait: every call asked for them as it began.
    fn known_timeouts(&self) -> Timeouts {
        self.0.timeouts.get().copied().unwrap_or_default()
    }

    /// Takes in a call that rings here and hands it to `on_incoming`.
    fn incoming(&self, client: Client, call: types::PhoneCallRequested, on_incoming: Callback<Call>) {
        let line = {
            let mut book = self.0.book();
            // Telegram may send it again; the first one counts.
            if book.calls.contains_key(&call.id) || book.calls.len() + book.placing >= MAX_CALLS {
                return;
            }
            let line = Arc::new(Line::incoming(call));
            book.calls.insert(line.id, line.clone());
            line
        };
        let calls = self.clone();
        let rang_at = Instant::now();
        // Not in the raw handler's own task: `run` waits for those when it stops, and this may last as long as the call.
        tokio::spawn(run_reported(client.clone(), UpdateKind::Raw, async move {
            let ring = calls.timeouts(&client).await.ring.saturating_sub(rang_at.elapsed());
            let missed = base::PhoneCallDiscardReason::PhoneCallDiscardReasonMissed;
            calls.end_after(&line, CallState::Ringing, ring, missed);
            let received = client.invoke(&functions::phone::ReceivedCall { peer: line.peer() }).await;
            // A 400 is a call that was over already: answered elsewhere, or missed while this client was away. The
            // request is optional, so any other error leaves the call ringing.
            if received.is_err_and(|e| e.rpc().is_some_and(|e| e.code == 400)) {
                calls.end(&line, None, CallEnd::Remote(None));
                return Ok(());
            }
            let call = Call { calls, line };
            if call.state() != CallState::Ringing {
                return Ok(());
            }
            // An `Err` or a panic leaves nobody to end the call.
            let guard = HangUp(Some(call.clone()));
            on_incoming(call).await?;
            guard.keep();
            Ok(())
        }));
    }

    /// Takes in what Telegram says about a call: each step counts once, whatever comes again.
    fn update(&self, call: base::PhoneCall) {
        use base::PhoneCall as P;
        let line = {
            let mut book = self.0.book();
            let known = book.calls.get(&id_of(&call)).cloned();
            let Some(line) = known else {
                if book.placing == 0 {
                    drop(book);
                    return self.unknown(&call);
                }
                // The oldest are likely about calls that ended here.
                if book.early.len() >= MAX_EARLY {
                    book.early.pop_front();
                }
                book.early.push_back(call);
                return;
            };
            line
        };
        match call {
            P::PhoneCallWaiting(c) if line.outgoing && c.receive_date.is_some() => self.ringing(&line),
            P::PhoneCallAccepted(c) if line.outgoing => self.accepted(line, c.g_b),
            P::PhoneCall(c) if !line.outgoing => self.confirmed(line, *c),
            P::PhoneCallDiscarded(c) => {
                let reason = c.reason.as_ref().map(PhoneCallDiscardReason::parse);
                self.end(&line, None, CallEnd::Remote(reason));
            }
            P::PhoneCallEmpty(_) => {
                self.end(&line, None, CallEnd::Remote(None));
            }
            _ => {}
        }
    }

    /// An update about a call that isn't in the book, with none being placed that it could be about: a call whose
    /// `phone.requestCall` seemed to fail has nobody here to end it.
    fn unknown(&self, call: &base::PhoneCall) {
        use base::PhoneCall as P;
        let (peer, video, callee) = match call {
            P::PhoneCallWaiting(c) => (call::peer(c.id, c.access_hash), c.video, c.participant_id),
            P::PhoneCallAccepted(c) => (call::peer(c.id, c.access_hash), c.video, c.participant_id),
            _ => return,
        };
        {
            let mut book = self.0.book();
            let now = Instant::now();
            book.lost.retain(|(_, until)| *until > now);
            let Some(lost) = book.lost.iter().position(|(user, _)| *user == callee) else { return };
            book.lost.remove(lost);
        }
        self.discard(peer, video, Duration::ZERO, base::PhoneCallDiscardReason::PhoneCallDiscardReasonMissed);
    }

    /// The callee's device got the call.
    fn ringing(&self, line: &Arc<Line>) {
        {
            let mut now = line.lock();
            if now.state != CallState::Calling {
                return;
            }
            now.state = CallState::Ringing;
            now.events.push_back(CallEvent::Ringing);
        }
        line.changed.notify_one();
        let missed = base::PhoneCallDiscardReason::PhoneCallDiscardReasonMissed;
        self.end_after(line, CallState::Ringing, self.known_timeouts().ring, missed);
    }

    /// The callee answered with `g_b`: the caller's part of the key agreement.
    fn accepted(&self, line: Arc<Line>, g_b: Vec<u8>) {
        let half = {
            let mut now = line.lock();
            let Some(half) = now.half.take() else { return };
            now.state = CallState::Connecting;
            now.events.push_back(CallEvent::Accepted);
            half
        };
        line.changed.notify_one();
        let disconnect = base::PhoneCallDiscardReason::PhoneCallDiscardReasonDisconnect;
        self.end_after(&line, CallState::Connecting, self.known_timeouts().connect, disconnect);
        let calls = self.clone();
        tokio::spawn(async move {
            if let Err(error) = calls.confirm(&line, half, &g_b).await {
                calls.fail(&line, &error);
            }
        });
    }

    async fn confirm(&self, line: &Line, half: Half, g_b: &[u8]) -> Result<()> {
        let client = self.client()?;
        let key = half.agree(g_b)?;
        let request = functions::phone::ConfirmCall {
            peer: line.peer(),
            g_a: half.public().to_vec(),
            key_fingerprint: dh::fingerprint(&key),
            protocol: self.protocol(),
        };
        let base::phone::PhoneCall::PhoneCall(answer) = client.invoke(&request).await?;
        match answer.phone_call {
            base::PhoneCall::PhoneCall(call) => self.ready(line, key, half.public(), *call),
            // A call that is over ends here with Telegram's reason; the error then changes nothing.
            other => {
                self.update(other);
                Err(Error::Unexpected("phone.confirmCall sent no confirmed call"))
            }
        }
    }

    /// Answers an incoming call with `g_b`: the first half of the callee's part of the key agreement.
    async fn answer(&self, line: &Line) -> Result<()> {
        let client = self.client()?;
        let half = Half::new(dh_group(&client).await?)?;
        let g_b = half.public().to_vec();
        {
            // Kept before the request goes out: the caller's answer may come before Telegram's.
            let mut now = line.lock();
            if now.state != CallState::Connecting {
                return Err(Error::Unexpected("the call ended while it was being accepted"));
            }
            now.half = Some(half);
        }
        let request = functions::phone::AcceptCall { peer: line.peer(), g_b, protocol: self.protocol() };
        let base::phone::PhoneCall::PhoneCall(answer) = client.invoke(&request).await?;
        use base::PhoneCall as P;
        let over = matches!(answer.phone_call, P::PhoneCallDiscarded(_) | P::PhoneCallEmpty(_));
        self.update(answer.phone_call);
        // Or it ended while the request was out: hung up here, or by an update.
        if over || matches!(line.lock().state, CallState::Ended(_)) {
            return Err(Error::Unexpected("the call ended while it was being accepted"));
        }
        Ok(())
    }

    /// The caller sent its `g_a`: the second half of the callee's part.
    fn confirmed(&self, line: Arc<Line>, mut call: types::PhoneCall) {
        let Some(half) = line.lock().half.take() else { return };
        let calls = self.clone();
        tokio::spawn(async move {
            let g_a = std::mem::take(&mut call.g_a_or_b);
            let agreed = dh::check_commitment(&g_a, &line.g_a_hash).and_then(|()| half.agree(&g_a));
            if let Err(error) = agreed.and_then(|key| calls.ready(&line, key, &g_a, call)) {
                calls.fail(&line, &error);
            }
        });
    }

    /// Both sides have a key: checks that it's the same one and opens the call to the app.
    fn ready(&self, line: &Line, key: [u8; 256], g_a: &[u8], call: types::PhoneCall) -> Result<()> {
        dh::check(dh::fingerprint(&key) == call.key_fingerprint, "the two sides' keys have different fingerprints")?;
        let base::PhoneCallProtocol::PhoneCallProtocol(protocol) = call.protocol;
        let offered: &[String] = self.0.installed.get().map_or(&[], |installed| &installed.library_versions);
        let mut library_versions = protocol.library_versions;
        // The first one is the pick.
        if !library_versions.first().is_some_and(|version| offered.contains(version)) {
            return Err(Error::Unexpected("Telegram picked a call protocol version this side didn't offer"));
        }
        library_versions.retain(|version| offered.contains(version));
        let custom_parameters = call.custom_parameters.map(|base::DataJSON::DataJSON(json)| json.data);
        let timeouts = self.known_timeouts();
        let ready = Arc::new(CallReady {
            emoji: emoji::fingerprint(&key, g_a),
            key: CallKey(key),
            library_versions,
            connections: call.connections.into_iter().filter_map(CallConnection::parse).collect(),
            p2p_allowed: call.p2p_allowed,
            custom_parameters,
            connect_timeout: timeouts.connect,
            packet_timeout: timeouts.packet,
        });
        {
            let mut now = line.lock();
            // Ended while the key was worked out.
            if now.state != CallState::Connecting {
                return Ok(());
            }
            now.state = CallState::Ready;
            now.ready_at = Some(Instant::now());
            now.ready = Some(ready.clone());
            now.events.push_back(CallEvent::Ready(ready));
        }
        line.changed.notify_one();
        Ok(())
    }

    /// Ends the call after `time` if it is still in `state`.
    fn end_after(&self, line: &Arc<Line>, state: CallState, time: Duration, reason: base::PhoneCallDiscardReason) {
        // Weak: the book holds the line while the call lives, and one that ended needn't wait for its timers.
        let (calls, line) = (self.clone(), Arc::downgrade(line));
        tokio::spawn(async move {
            tokio::time::sleep(time).await;
            if let Some(line) = line.upgrade() {
                calls.finish(&line, Some(&state), CallEnd::TimedOut, reason);
            }
        });
    }

    /// Ends the call because `error` keeps it from going on.
    fn fail(&self, line: &Line, error: &Error) {
        if error.is("CALL_ALREADY_ACCEPTED") || error.is("CALL_ALREADY_DECLINED") {
            // Another device was faster: the call is that device's now, or over, and not this one's to discard.
            self.end(line, None, CallEnd::Remote(None));
            return;
        }
        let end = match error {
            &Error::Security(what) => CallEnd::Security(what),
            error => CallEnd::Failed(error.to_string()),
        };
        let reason = base::PhoneCallDiscardReason::PhoneCallDiscardReasonDisconnect;
        self.finish(line, None, end, reason);
    }

    /// [`Line::end`], and [`discard`](Self::discard); `None` when there was no call to end.
    fn finish(
        &self,
        line: &Line,
        only: Option<&CallState>,
        end: CallEnd,
        reason: base::PhoneCallDiscardReason,
    ) -> Option<JoinHandle<Result<()>>> {
        // From before the call leaves the book, so a client that stops finds it there or here.
        let _busy = Busy::new(&self.0);
        let talked = self.end(line, only, end)?;
        Some(self.discard(line.peer(), line.video, talked, reason))
    }

    /// Tells Telegram a call is over, on a task of its own: the call has ended here, so a caller that stops waiting
    /// couldn't send it again.
    fn discard(
        &self,
        peer: base::InputPhoneCall,
        video: bool,
        talked: Duration,
        reason: base::PhoneCallDiscardReason,
    ) -> JoinHandle<Result<()>> {
        let duration = i32::try_from(talked.as_secs()).unwrap_or(i32::MAX);
        let request = functions::phone::DiscardCall { video, peer, duration, reason, connection_id: 0 };
        let (client, busy) = (self.client(), Busy::new(&self.0));
        tokio::spawn(async move {
            let _busy = busy;
            client?.invoke(&request).await.map(drop)
        })
    }

    /// [`Line::end`], and forgets the call.
    fn end(&self, line: &Line, only: Option<&CallState>, end: CallEnd) -> Option<Duration> {
        let talked = line.end(only, end)?;
        let mut book = self.0.book();
        // One that never got into the book may share its id with one that did.
        if book.calls.get(&line.id).is_some_and(|known| std::ptr::eq(Arc::as_ptr(known), line)) {
            book.calls.remove(&line.id);
        }
        Some(talked)
    }

    /// Ends every call as the client stops, and has those being placed end themselves.
    async fn hang_up_all(&self) {
        let lines: Vec<Arc<Line>> = {
            let mut book = self.0.book();
            book.stops += 1;
            book.calls.values().cloned().collect()
        };
        for line in lines {
            Call { calls: self.clone(), line }.end_now();
        }
        let _ = tokio::time::timeout(STOP_WAIT, self.idle()).await;
    }

    /// Waits until no `phone.requestCall` or `phone.discardCall` is out.
    async fn idle(&self) {
        loop {
            let changed = self.0.idle.notified();
            if self.0.book().busy == 0 {
                return;
            }
            changed.await;
        }
    }
}

/// The prime and generator for one call, asked for each time, as Telegram wants, and checked.
async fn dh_group(client: &Client) -> Result<Group> {
    // Version 0 is never the current one. The exponents come from this computer's own random numbers alone.
    let request = functions::messages::GetDhConfig { version: 0, random_length: 0 };
    match client.invoke(&request).await? {
        base::messages::DhConfig::DhConfig(config) => Group::check(config.g, &config.p),
        base::messages::DhConfig::DhConfigNotModified(_) => {
            Err(Error::Unexpected("messages.getDhConfig sent no prime"))
        }
    }
}

fn id_of(call: &base::PhoneCall) -> i64 {
    use base::PhoneCall as P;
    match call {
        P::PhoneCallEmpty(c) => c.id,
        P::PhoneCallWaiting(c) => c.id,
        P::PhoneCallRequested(c) => c.id,
        P::PhoneCallAccepted(c) => c.id,
        P::PhoneCall(c) => c.id,
        P::PhoneCallDiscarded(c) => c.id,
    }
}
