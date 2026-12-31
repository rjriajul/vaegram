use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use tokio::sync::oneshot;

use super::internals::data_center::Dc;
use super::pacer::{Direction, Pace, Pacer, Rate};
use super::quota::Sent;
use super::{Events, Known, Request, Salt, Session, Tally, WeakSession, init_connection};
use crate::client::quiet;
use crate::connection::{MIN_RATE, Options};
use crate::crypto::rsa::PublicKey;
use crate::enums::ClientEvent;
use crate::errors::{Error, Result};
use crate::raw::{Deserializable, RemoteCall, base, functions};

const IDLE: Duration = Duration::from_secs(15);
// The least a part gets: two 512 KiB parts at MIN_RATE, what an upload connection carries.
pub(crate) const MIN_PART_TIMEOUT: Duration = Duration::from_secs(2 * (512 << 10) / MIN_RATE);
const MAX_TIMEOUTS: usize = 3;
// Rounds of dials for a lease that would have no connection at all because every one was refused, with a pause of a
// second after the first and two after the second.
const MAX_DIALS: u32 = 3;
const DIAL_PAUSE: Duration = Duration::from_secs(1);
// How much longer than the first connection to open the others of a lease may take. A lost SYN goes again after a
// second and once more two seconds later, so a connection that is still opening then most likely never will, and the
// transfer starts on the ones it has rather than wait out CONNECT_TIMEOUT three times.
const STRAGGLER: Duration = Duration::from_secs(3);
// Server errors a part waits out, a second for the first and twice as long for each after it: 63 s in all, about
// the minute other clients give a file part.
const MAX_SERVER_ERRORS: u32 = 6;
const FIRST_SERVER_ERROR_WAIT: Duration = Duration::from_secs(1);
// A CDN gets at most this per wait, so one that keeps flooding is soon given up on and the master DC serves the part.
const MAX_CDN_FLOOD_WAIT: Duration = Duration::from_secs(60);

// Telegram shares a DC's auth key between its main and media-only addresses, so the key is kept per DC and the
// connections per address.
#[derive(Default)]
pub(crate) struct TransferPool {
    slots: Mutex<HashMap<(i32, bool), Arc<Slot>>>,
    // Goes up on each `close_all`, so a lease still opening connections knows to close them.
    epoch: AtomicU64,
    // Woken by each `close_all`, so a lease opening a connection, or pausing before it dials again, ends at once.
    closing: tokio::sync::Notify,
    // Set by `shut`: no lease opens anything any more.
    shut: AtomicBool,
    // Set for a client that must not reach Telegram (`Client::offline`, the clients of `crate::test`): one of the
    // `DIALS`, `OFFLINE`, `TEST` below.
    local: AtomicU8,
    // One per DC and direction, shared by every transfer there.
    pacers: Mutex<HashMap<(i32, Direction), Arc<Pacer>>>,
}

#[derive(Default)]
struct Slot {
    opening: tokio::sync::Mutex<()>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    auth_key: Option<[u8; 256]>,
    key_made: Option<tokio::time::Instant>,
    // The salt a connection on this key last had, so a new one doesn't start from 0 and bounce its first parts.
    salt: Salt,
    sessions: HashMap<Dc, Vec<WeakSession>>,
    // Numbers handed out so far, so an observer can tell this DC's connections apart.
    opened: u32,
    // How long the latest connection took to open, which through a slow proxy can be more than STRAGGLER.
    opens_in: Duration,
}

impl Slot {
    fn live(&self, dc: Dc) -> Vec<Session> {
        self.state.lock().unwrap().sessions.get(&dc).into_iter().flatten().filter_map(WeakSession::upgrade).collect()
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Auth<'a> {
    Home(&'a Session, i32),
    Cdn(&'a PublicKey),
}

pub(crate) struct Lease {
    pub(crate) sessions: Vec<Session>,
    // Whether the connections idle a while after it, for the next lease to pick up; a local lease opened none.
    linger: bool,
}

const DIALS: u8 = 0;
const OFFLINE: u8 = 1;
const TEST: u8 = 2;

impl TransferPool {
    pub(crate) fn clear(&self) {
        self.slots.lock().unwrap().clear();
    }

    pub(crate) fn forget(&self, dc: Dc) {
        self.slots.lock().unwrap().remove(&(dc.id, dc.test));
    }

    /// [`forget`](Self::forget), once the DC turned `key` down, so the next lease makes a new one and imports the
    /// authorization again; not when another transfer has already done that.
    pub(crate) fn forget_key(&self, dc: Dc, key: &[u8; 256]) {
        let mut slots = self.slots.lock().unwrap();
        let slot = slots.get(&(dc.id, dc.test));
        if slot.is_some_and(|slot| slot.state.lock().unwrap().auth_key.as_ref() == Some(key)) {
            slots.remove(&(dc.id, dc.test));
        }
    }

    /// Closes every file connection, also the ones a lease is still opening, and forgets the keys, so the next
    /// lease starts over.
    pub(crate) fn close_all(&self) {
        // Bumped under the map lock, so a lease either gets a slot this drains or sees the new epoch.
        let slots: Vec<Arc<Slot>> = {
            let mut map = self.slots.lock().unwrap();
            self.epoch.fetch_add(1, Ordering::AcqRel);
            map.drain().map(|(_, slot)| slot).collect()
        };
        self.closing.notify_waiters();
        for slot in slots {
            let state = slot.state.lock().unwrap();
            state.sessions.values().flatten().filter_map(WeakSession::upgrade).for_each(|s| s.close());
        }
    }

    /// `close_all` for good: later leases fail with `Error::Disconnected`.
    pub(crate) fn shut(&self) {
        self.shut.store(true, Ordering::Release);
        self.close_all();
    }

    /// The pacer of this client's parts to DC `dc_id` in `direction` at `rate`, which every transfer
    /// there shares, so two at once get the rate between them. Made once: a rate comes from the builder or, without
    /// one, is the default without Premium, so it's the same for a DC and direction for as long as the client lives.
    pub(crate) fn pacer(&self, dc_id: i32, direction: Direction, rate: Rate) -> Arc<Pacer> {
        let mut pacers = self.pacers.lock().unwrap();
        pacers.entry((dc_id, direction)).or_insert_with(|| Arc::new(Pacer::new(rate))).clone()
    }

    /// Serves transfers to `dc` from `session`, already keyed, instead of dialing a connection there.
    #[cfg(test)]
    pub(crate) fn insert(&self, dc: Dc, session: &Session) {
        let slot = self.slots.lock().unwrap().entry((dc.id, dc.test)).or_default().clone();
        let mut state = slot.state.lock().unwrap();
        (state.auth_key, state.key_made, state.salt) = (Some(*session.auth_key()), session.key_made, session.salt());
        state.sessions.entry(dc).or_default().push(session.downgrade());
    }

    /// Never dials again: a lease gets the home session itself for the home DC (and, in tests, the sessions
    /// `insert` gave it), and fails for any other DC: with `Error::Disconnected` when `offline`, with
    /// [`TestError::NoConnection`](crate::test::TestError::NoConnection) otherwise.
    pub(crate) fn keep_local(&self, offline: bool) {
        self.local.store(if offline { OFFLINE } else { TEST }, Ordering::Release);
    }

    /// Why a connection to `dc_id` can't be opened, for a pool that [`keep_local`](Self::keep_local) holds back.
    pub(crate) fn refusal(&self, dc_id: i32) -> Option<Error> {
        match self.local.load(Ordering::Acquire) {
            DIALS => None,
            OFFLINE => Some(Error::Disconnected),
            _ => Some(crate::test::TestError::NoConnection { dc_id }.into()),
        }
    }

    /// A lease of the sessions this pool already has for `dc`, or else of the home session when `dc` is home; it
    /// dials nothing. `None` when there is neither.
    fn local_lease(&self, dc: Dc, count: usize, auth: Auth<'_>) -> Option<Lease> {
        let mut sessions =
            self.slots.lock().unwrap().get(&(dc.id, dc.test)).map_or_else(Vec::new, |slot| slot.live(dc));
        if let Auth::Home(home, _) = auth {
            if sessions.is_empty() && home.dc_id() == dc.id {
                sessions.push(home.clone());
            }
        }
        if sessions.is_empty() {
            return None;
        }
        sessions.truncate(count);
        Some(Lease { sessions, linger: false })
    }

    pub(crate) async fn lease(
        &self,
        dc: Dc,
        count: usize,
        auth: Auth<'_>,
        options: &Options,
        events: &Arc<Events>,
    ) -> Result<Lease> {
        self.lease_keyed_at(dc, dc, count, auth, options, events).await
    }

    /// [`lease`](Self::lease) of connections to `dc` that, when the DC has no key yet, makes the permanent key and
    /// imports the authorization on `main`, the DC's main address: a media-only address only
    /// serves file requests, and under PFS each of its connections makes and binds a temporary key of its own.
    pub(crate) async fn lease_keyed_at(
        &self,
        main: Dc,
        dc: Dc,
        count: usize,
        auth: Auth<'_>,
        options: &Options,
        events: &Arc<Events>,
    ) -> Result<Lease> {
        // CDN DCs keep no permanent key to bind a temporary one to.
        let rebind = || match auth {
            Auth::Home(home, _) => home.pfs.clone(),
            Auth::Cdn(_) => None,
        };
        if self.shut.load(Ordering::Acquire) {
            return Err(Error::Disconnected);
        }
        if let Some(refused) = self.refusal(dc.id) {
            return self.local_lease(dc, count, auth).ok_or(refused);
        }
        let (epoch, slot) = {
            let mut map = self.slots.lock().unwrap();
            (self.epoch.load(Ordering::Acquire), map.entry((dc.id, dc.test)).or_default().clone())
        };
        // Connections that are open serve a lease of no more than them at once, also while a larger one opens others.
        let mut sessions = slot.live(dc);
        if sessions.len() >= count.max(1) {
            sessions.truncate(count);
            return Ok(Lease { sessions, linger: true });
        }
        drop(sessions);
        let _opening = slot.opening.lock().await;
        let number = || {
            let mut state = slot.state.lock().unwrap();
            state.opened += 1;
            state.opened
        };
        let mut sessions = slot.live(dc);
        let (key, mut opens_in) = {
            let state = slot.state.lock().unwrap();
            let home = match auth {
                Auth::Home(home, _) if home.dc_id() == dc.id => Some(home.known_key()),
                _ => None,
            };
            let salt = sessions.first().map_or(state.salt, Session::salt);
            let known = state.auth_key.map(|key| Known { key, salt, made: state.key_made });
            (home.or(known), state.opens_in)
        };
        // A refused CDN isn't dialed again: the master DC serves its file.
        let redial = matches!(auth, Auth::Home(..)) && options.retry.0.retries_file_parts();
        // The connection the key was made on, when that was the main address rather than `dc`.
        let mut keyed = None;
        let key = match key {
            Some(key) => key,
            None => {
                let cdn_key = match auth {
                    Auth::Cdn(key) => Some(key),
                    Auth::Home(..) => None,
                };
                let n = number();
                let dial = || Session::connect_transfer(main, None, cdn_key, options, events.clone(), rebind(), n);
                let open = async {
                    let mut round = 1;
                    loop {
                        let start = tokio::time::Instant::now();
                        let opened = self.open(epoch, options, &dial).await;
                        opens_in = start.elapsed();
                        match opened {
                            Err(e) if redial && round < MAX_DIALS && is_refusal(&e) => {}
                            opened => return opened,
                        }
                        self.pause(epoch, DIAL_PAUSE * round).await?;
                        round += 1;
                    }
                };
                let session = match auth {
                    Auth::Cdn(_) => open.await?,
                    Auth::Home(home, api_id) => {
                        // Asked for while the key is being made: the home DC doesn't need to know it. A failed dial
                        // ends both, a failed export waits for the dial, whose error counts more.
                        let export = || async {
                            let export = functions::auth::ExportAuthorization { dc_id: dc.id };
                            // Same as everything else this client sends, when it wants no updates.
                            match options.no_updates {
                                true => home.invoke(&quiet(export)).await,
                                false => home.invoke(&export).await,
                            }
                        };
                        let (session, exported) = tokio::try_join!(open, async { Ok(export().await) })?;
                        let import = async |exported| {
                            let base::auth::ExportedAuthorization::ExportedAuthorization(e) = exported;
                            let import = functions::auth::ImportAuthorization { id: e.id, bytes: e.bytes };
                            match options.no_updates {
                                true => session.invoke(&init_connection(api_id, options, quiet(import))).await,
                                false => session.invoke(&init_connection(api_id, options, import)).await,
                            }
                        };
                        match import(exported?).await {
                            // A dial tried again takes a while, and Telegram takes an export only for a short time.
                            Err(Error::Rpc(e)) if e.is("AUTH_BYTES_INVALID") => import(export().await?).await?,
                            imported => imported?,
                        };
                        session
                    }
                };
                let key = session.known_key();
                let mut state = slot.state.lock().unwrap();
                (state.auth_key, state.key_made) = (Some(key.key), key.made);
                drop(state);
                match main == dc {
                    true => sessions.push(session),
                    false => keyed = Some(session),
                }
                key
            }
        };
        let missing = count.saturating_sub(sessions.len());
        let connect = |_: usize| {
            let n = number();
            let dial = move || Session::connect_transfer(dc, Some(key), None, options, events.clone(), rebind(), n);
            let (opening, slot) = (self.open(epoch, options, dial), &slot);
            async move {
                let start = tokio::time::Instant::now();
                match opening.await {
                    // The pool closed meanwhile: that ends the lease, not one connection of it.
                    Err(Error::Disconnected) => Err(Error::Disconnected),
                    opened => {
                        if opened.is_ok() {
                            slot.state.lock().unwrap().opens_in = start.elapsed();
                        }
                        Ok(opened)
                    }
                }
            }
        };
        let mut failed = Vec::new();
        let (mut dialing, mut round) = (missing, 1);
        loop {
            let mut refused = Vec::new();
            // With connections open already, the new ones get the time those took on top.
            let late = (!sessions.is_empty()).then(|| tokio::time::Instant::now() + opens_in + STRAGGLER);
            for opened in open_all((0..dialing).map(&connect), late).await? {
                match opened {
                    Ok(session) => sessions.push(session),
                    Err(e) if is_refusal(&e) => refused.push(e),
                    Err(e) => failed.push(e),
                }
            }
            // One connection is enough to go on with, so only a lease without any waits to dial the refused again.
            if refused.is_empty() || !sessions.is_empty() || !redial || round == MAX_DIALS {
                failed.append(&mut refused);
                break;
            }
            dialing = refused.len();
            self.pause(epoch, DIAL_PAUSE * round).await?;
            round += 1;
        }
        // Fewer connections than asked for still carry every part: the caller spreads its workers over the ones there
        // are. With none at all there is nothing to carry them, and one of the errors is the lease's.
        let last = if sessions.is_empty() { failed.pop() } else { None };
        for error in failed {
            events.emit(ClientEvent::ConnectFailed { dc: dc.id, error: Arc::new(error) });
        }
        if let Some(e) = last {
            return Err(e);
        }
        let mut state = slot.state.lock().unwrap();
        // Checked under the lock close_all takes after its bump: either it sees these sessions, or this sees the bump.
        if self.closed_since(epoch) {
            drop(state);
            sessions.iter().chain(&keyed).for_each(Session::close);
            return Err(Error::Disconnected);
        }
        state.salt = sessions.first().map_or(key.salt, Session::salt);
        state.sessions.insert(dc, sessions.iter().map(Session::downgrade).collect());
        if let Some(keyed) = &keyed {
            state.sessions.entry(main).or_default().push(keyed.downgrade());
        }
        drop(state);
        // Released like a lease: it idles on the main address a while, for a lease there to pick up.
        drop(keyed.map(|session| Lease { sessions: vec![session], linger: true }));
        sessions.truncate(count);
        Ok(Lease { sessions, linger: true })
    }

    /// Whether a `close_all` or `shut` came since `epoch`.
    fn closed_since(&self, epoch: u64) -> bool {
        self.shut.load(Ordering::Acquire) || self.epoch.load(Ordering::Acquire) != epoch
    }

    /// Opens a connection with `dial`, and again after a timeout, as a part goes again after one: up to MAX_TIMEOUTS
    /// tries in all, unless the retry policy turns that off. A `close_all` or `shut` since `epoch` ends it with
    /// `Error::Disconnected`, in the middle of a dial too.
    async fn open<F: Future<Output = Result<Session>>>(
        &self,
        epoch: u64,
        options: &Options,
        dial: impl Fn() -> F,
    ) -> Result<Session> {
        let own = options.retry.0.retries_file_parts();
        // Made before the check, so a close right after it isn't missed.
        let mut closing = std::pin::pin!(self.closing.notified());
        if self.closed_since(epoch) {
            return Err(Error::Disconnected);
        }
        let mut tries = 1;
        loop {
            let opened = tokio::select! {
                opened = dial() => opened,
                () = &mut closing => return Err(Error::Disconnected),
            };
            match opened {
                Err(Error::Io(e)) if own && tries < MAX_TIMEOUTS && e.kind() == std::io::ErrorKind::TimedOut => {}
                opened => return opened,
            }
            tries += 1;
        }
    }

    /// Sleeps `pause`; a `close_all` or `shut` since `epoch` ends it at once with `Error::Disconnected`.
    async fn pause(&self, epoch: u64, pause: Duration) -> Result<()> {
        // Made before the check, as in `open`.
        let closing = self.closing.notified();
        if self.closed_since(epoch) {
            return Err(Error::Disconnected);
        }
        tokio::select! {
            () = tokio::time::sleep(pause) => Ok(()),
            () = closing => Err(Error::Disconnected),
        }
    }
}

/// What each of `dials` came to, once all have ended or it is `late`: STRAGGLER after the first that opened, unless
/// given. The ones still opening then are given up on.
async fn open_all<F: Future<Output = Result<Result<Session>>>>(
    dials: impl Iterator<Item = F>,
    mut late: Option<tokio::time::Instant>,
) -> Result<Vec<Result<Session>>> {
    let mut dials: Vec<_> = dials.map(|dial| Some(Box::pin(dial))).collect();
    let mut ended = Vec::with_capacity(dials.len());
    loop {
        let next = poll_fn(|cx| {
            for dial in &mut dials {
                let Some(opening) = dial else { continue };
                if let Poll::Ready(opened) = opening.as_mut().poll(cx) {
                    *dial = None;
                    return Poll::Ready(Some(opened));
                }
            }
            if dials.iter().all(Option::is_none) { Poll::Ready(None) } else { Poll::Pending }
        });
        let next = match late {
            Some(late) => tokio::time::timeout_at(late, next).await,
            None => Ok(next.await),
        };
        match next {
            Ok(Some(opened)) => {
                let opened = opened?;
                if opened.is_ok() {
                    late.get_or_insert_with(|| tokio::time::Instant::now() + STRAGGLER);
                }
                ended.push(opened);
            }
            Ok(None) => return Ok(ended),
            Err(_) => {
                let slow =
                    || std::io::Error::new(std::io::ErrorKind::TimedOut, "connecting took longer than the others");
                ended.extend(dials.iter().flatten().map(|_| Err(slow().into())));
                return Ok(ended);
            }
        }
    }
}

/// Whether the address turned the connection down or couldn't be reached, which a later dial may: not a timeout,
/// which `open` dials again after at once, nor a proxy's refusal or a bad answer.
fn is_refusal(e: &Error) -> bool {
    use std::io::ErrorKind::{
        ConnectionAborted, ConnectionRefused, ConnectionReset, HostUnreachable, NetworkDown, NetworkUnreachable,
    };
    let Error::Io(e) = e else { return false };
    matches!(
        e.kind(),
        ConnectionRefused | ConnectionReset | ConnectionAborted | HostUnreachable | NetworkUnreachable | NetworkDown
    )
}

impl Drop for Lease {
    fn drop(&mut self) {
        if !self.linger {
            return;
        }
        let sessions = std::mem::take(&mut self.sessions);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                tokio::time::sleep(IDLE).await;
                drop(sessions);
            });
        }
    }
}

/// How long a part may take on a connection that has `in_flight` bytes of this transfer's parts asked for at once:
/// all of them at MIN_RATE, as this one may come last, and never under MIN_PART_TIMEOUT. Only this transfer's parts
/// count: another transfer leasing the same pooled connection meanwhile adds its own, which this doesn't see, so on
/// a link near MIN_RATE a part can time out early and go again on a fresh connection, up to MAX_TIMEOUTS times. A
/// dead connection is found by the session's silence watch, which counts every byte written on it that the server
/// isn't known to have got.
pub(crate) fn part_timeout(in_flight: u64) -> Duration {
    MIN_PART_TIMEOUT.max(Duration::from_secs(in_flight / MIN_RATE))
}

/// A file part's request, made for each send of it: one read from a file holds no bytes here while it
/// waits for its turn or its answer.
pub(crate) trait PartBody: Sync {
    fn body(&self) -> impl Future<Output = Result<Vec<u8>>> + Send;
}

/// A request small enough to keep.
impl PartBody for Vec<u8> {
    async fn body(&self) -> Result<Vec<u8>> {
        Ok(self.clone())
    }
}

pub(crate) async fn invoke_part<R: RemoteCall>(session: &Session, request: &R, timeout: Duration) -> Result<R::Return> {
    let answer = invoke_paced_part(session, request, timeout, Pace::default()).await?;
    Ok(R::Return::from_bytes(&answer)?)
}

/// [`invoke_paced_part`] for `upload.saveFilePart` and `upload.saveBigFilePart`: a `false` answer is sent again like a
/// server error, and still `false` after the bound fails, naming the part.
pub(crate) async fn invoke_saved_part<R: RemoteCall<Return = bool>>(
    session: &Session,
    part: &impl PartBody,
    timeout: Duration,
    pace: Pace<'_>,
    file_part: i32,
) -> Result<()> {
    let refused = |answer: &[u8]| matches!(bool::from_bytes(answer), Ok(false));
    let answer = invoke_part_on(session, R::NAME, part, timeout, false, pace, refused).await?;
    if bool::from_bytes(&answer)? {
        return Ok(());
    }
    Err(Error::other(format!("{} refused part {file_part} of the file: it answered false", R::NAME)))
}

/// [`invoke_part`], each send of it, a resend too, waiting its turn as `pace` says first. Returns the answer unread, so
/// a file's bytes can stay where they are.
pub(crate) async fn invoke_paced_part<R: RemoteCall>(
    session: &Session,
    request: &R,
    timeout: Duration,
    pace: Pace<'_>,
) -> Result<Vec<u8>> {
    let request = request.try_to_bytes()?;
    invoke_part_on(session, R::NAME, &request, timeout, false, pace, |_| false).await
}

pub(crate) async fn invoke_cdn_part<R: RemoteCall>(
    session: &Session,
    request: &R,
    timeout: Duration,
) -> Result<R::Return> {
    let request = request.try_to_bytes()?;
    let answer = invoke_part_on(session, R::NAME, &request, timeout, true, Pace::default(), |_| false).await?;
    Ok(R::Return::from_bytes(&answer)?)
}

// One part that gives up fails a transfer of thousands, so besides what the retry policy asks for, timeouts and
// server errors get bounded retries of their own, unless the policy turns them off (`NoRetries` does). A CDN part
// that gives up only hands its download to the master DC, so it gets no server error retries.
async fn invoke_part_on(
    session: &Session,
    name: &'static str,
    part: &impl PartBody,
    timeout: Duration,
    cdn: bool,
    pace: Pace<'_>,
    // An answer that counts as a failed send, retried like a server error.
    refused: fn(&[u8]) -> bool,
) -> Result<Vec<u8>> {
    // Parts go straight to their session, so the user's request_timeout still has to count.
    let timeout = timeout.max(session.options().request_timeout);
    let cap = cdn.then_some(MAX_CDN_FLOOD_WAIT);
    let own = session.retries_file_parts();
    let (mut timeouts, mut server_errors, mut tally) = (0, 0, Tally::default());
    // How long this send waits: `timeout`, or what is left of it on a connection that came up while the part waited.
    // And whether the part went on to such a connection before.
    let (mut left, mut moved) = (timeout, false);
    // The end of the last FLOOD_WAIT the policy was asked about and the pacer took over: it sends the part again before
    // that, and a refusal until then is the same wait.
    let mut asked: Option<tokio::time::Instant> = None;
    loop {
        // Read before the request is queued, so a timeout tells a part that went down with its connection from one
        // that went on to the connection that came up after a drop.
        let (sent, reconnects, result) = if pace.gated {
            invoke_gated(session, name, part.body().await?, left, pace).await?
        } else {
            let sent = match pace.pacer {
                Some(pacer) => pacer.pace_apart(pace.bytes).await,
                None => None,
            };
            let body = part.body().await;
            if let (Some(pacer), Err(_)) = (pace.pacer, &body) {
                pacer.settle(sent, &body);
            }
            let body = body?;
            (sent, session.reconnects(), send_body(session, name, body, crate::observe::current_tag(), left).await)
        };
        let windowed = pace.pacer.is_some_and(|pacer| pacer.settle(sent, &result));
        left = timeout;
        // A part that came after the connection ended, or went out on an earlier one, hears of a lost key too: it is
        // safe to send again even if it ran, which is all that `Disconnected` leaves open.
        let result = match result {
            Err(Error::Disconnected) => Err(session.ended()),
            result => result,
        };
        let e = match &result {
            Ok(answer) if refused(answer) && own && !cdn && server_errors < MAX_SERVER_ERRORS => {
                server_errors += 1;
                let wait = FIRST_SERVER_ERROR_WAIT * 2u32.pow(server_errors - 1);
                tally.slept += wait;
                tokio::time::sleep(wait).await;
                continue;
            }
            Ok(_) => return result,
            Err(e) => e,
        };
        let now = tokio::time::Instant::now();
        if windowed && asked.is_some_and(|until| now < until) {
            continue;
        }
        tally.failed(e);
        let wait = match session.should_retry(name, e, tally, cap, !cdn) {
            // The pacer holds the part back until the quota has room.
            ControlFlow::Continue(wait) if windowed => {
                asked = Some(now + wait);
                tally.slept += wait;
                continue;
            }
            ControlFlow::Continue(wait) => wait,
            ControlFlow::Break(()) if own && matches!(e, Error::Timeout) && timeouts + 1 < MAX_TIMEOUTS => {
                timeouts += 1;
                match session.up_since() {
                    // Dropped meanwhile, by another part's timeout or for any other reason: the part went on to the
                    // connection that came up after, which gets the rest of a whole timeout before it is restarted too.
                    // So the part neither waits a second whole one on it nor restarts it right after another part did.
                    Some((now_on, up)) if now_on != reconnects => match timeout.checked_sub(up.elapsed()) {
                        Some(rest) if !rest.is_zero() => {
                            // Only part of that timeout went by on this connection, so the first one isn't counted:
                            // the part still gets every whole try here. Later ones are, so a connection that keeps
                            // dropping still ends it.
                            if !std::mem::replace(&mut moved, true) {
                                timeouts -= 1;
                            }
                            left = rest;
                        }
                        _ => session.restart_since(now_on)?,
                    },
                    // The part most likely went down with a connection the server stopped answering on: open a fresh
                    // one, which sends the other parts waiting on it again too. Not when another part's timeout
                    // already had it dropped since this one went out and it isn't back yet.
                    _ => session.restart_since(reconnects)?,
                }
                Duration::ZERO
            }
            // A connection that comes back under a new temporary key fails what it had asked for under the old one,
            // as it can't tell whether that ran. A part may run twice, and the connection is there for it.
            ControlFlow::Break(())
                if own && matches!(e, Error::Disconnected) && still_open(session) && timeouts + 1 < MAX_TIMEOUTS =>
            {
                timeouts += 1;
                Duration::ZERO
            }
            // Clients commonly send a part again after a pause: Telegram's trouble, not the
            // request's.
            ControlFlow::Break(()) if own && !cdn && is_server_error(e) && server_errors < MAX_SERVER_ERRORS => {
                server_errors += 1;
                FIRST_SERVER_ERROR_WAIT * 2u32.pow(server_errors - 1)
            }
            ControlFlow::Break(()) => return result,
        };
        tally.slept += wait;
        tokio::time::sleep(wait).await;
    }
}

/// Sends a request made already and returns its answer as it came.
async fn send_body(
    session: &Session,
    name: &'static str,
    body: Vec<u8>,
    tag: Option<u64>,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let (answer, answered) = oneshot::channel();
    let request = Request { name, body, tag, answer };
    session.requests.send(request).map_err(|_| Error::Disconnected)?;
    let answer = tokio::time::timeout(timeout, answered).await.map_err(|_| Error::Timeout)?;
    answer.map_err(|_| Error::Disconnected)?
}

/// One send of a part that holds its connection's gate, and before it goes waits its turn on the pacer with the gate
/// already its own; it gives the gate up once answered, so a part sleeping off a flood lets another go meanwhile.
/// Returns the connection's [`Session::reconnects`] when it went out, with the answer.
///
/// It runs on a task of its own, which ends when the caller stops waiting: the reader of a stream may take its next
/// chunk much later or never, and nothing polls the download until then. Held by the download itself, the gates would
/// stop every other large download from the DC for as long.
async fn invoke_gated(
    session: &Session,
    name: &'static str,
    body: Vec<u8>,
    timeout: Duration,
    pace: Pace<'_>,
) -> Result<(Option<Sent>, u64, Result<Vec<u8>>)> {
    let (session, pacer, bytes) = (session.clone(), pace.pacer.cloned(), pace.bytes);
    let tag = crate::observe::current_tag();
    let (mut done, sent) = oneshot::channel();
    tokio::spawn(async move {
        let send = async {
            let _gate = session.gate().enter().await;
            let place = match pacer {
                Some(pacer) => pacer.pace(bytes).await,
                None => None,
            };
            let reconnects = session.reconnects();
            (place, reconnects, send_body(&session, name, body, tag, timeout).await)
        };
        tokio::select! {
            sent = send => drop(done.send(sent)),
            () = done.closed() => {}
        }
    });
    sent.await.map_err(|_| Error::Disconnected)
}

/// Whether the session goes on: neither closed nor ended, though it may be reconnecting.
fn still_open(session: &Session) -> bool {
    !session.control.closed() && !session.requests.is_closed()
}

// A 500 such as INTERNAL or WORKER_BUSY_TOO_LONG_RETRY, or a negative code such as -503 Timeout.
fn is_server_error(e: &Error) -> bool {
    matches!(e, Error::Rpc(e) if e.code >= 500 || e.code < 0 || e.is("WORKER_BUSY_TOO_LONG_RETRY"))
}

pub(crate) fn workers(parts: i32, part_size: u64, budget: u64) -> usize {
    ((budget / part_size) as usize).clamp(1, parts.max(1) as usize)
}

pub(crate) fn take(next: &AtomicI32, count: i32) -> Option<i32> {
    let part = next.fetch_add(1, Ordering::Relaxed);
    (part < count).then_some(part)
}

pub(crate) type Report<'a> = Box<dyn FnMut(u64, u64) + Send + 'a>;

// The callback runs under the lock, so `done` only grows even when parts finish out of order.
pub(crate) struct Progress<'a> {
    total: u64,
    state: Mutex<(u64, Option<Report<'a>>)>,
}

impl<'a> Progress<'a> {
    pub(crate) fn new(report: Option<Report<'a>>, total: u64) -> Self {
        Progress { total, state: Mutex::new((0, report)) }
    }

    pub(crate) fn add(&self, bytes: usize) {
        let (done, report) = &mut *self.state.lock().unwrap();
        *done += bytes as u64;
        if let Some(report) = report {
            report(*done, self.total);
        }
    }
}

pub(crate) async fn try_join_all<T, F: Future<Output = Result<T>>>(futures: impl Iterator<Item = F>) -> Result<Vec<T>> {
    let mut futures: Vec<_> = futures.map(|f| Some(Box::pin(f))).collect();
    let mut outputs: Vec<Option<T>> = futures.iter().map(|_| None).collect();
    poll_fn(|cx| {
        let mut pending = false;
        for (slot, output) in futures.iter_mut().zip(&mut outputs) {
            let Some(future) = slot else { continue };
            match future.as_mut().poll(cx) {
                Poll::Ready(Ok(value)) => (*output, *slot) = (Some(value), None),
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => pending = true,
            }
        }
        if pending { Poll::Pending } else { Poll::Ready(Ok(())) }
    })
    .await?;
    Ok(outputs.into_iter().flatten().collect())
}

#[cfg(test)]
mod tests {
    use std::ops::ControlFlow;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
    use std::time::Duration;

    use super::{
        Auth, MAX_CDN_FLOOD_WAIT, MIN_PART_TIMEOUT, Progress, PublicKey, Session, TransferPool, invoke_cdn_part,
        invoke_paced_part, invoke_part, part_timeout, take, try_join_all, workers,
    };
    use crate::Client;
    use crate::connection::slow_link::SlowLink;
    use crate::connection::{Framing, MIN_RATE, Options, RecvBuf, Transport};
    use crate::crypto::mtproto;
    use crate::enums::ClientEvent;
    use crate::errors::{Error, Result, RpcError};
    use crate::raw::core::msg_container;
    use crate::raw::{Identifiable, Serializable, base, functions, types};
    use crate::session::internals::data_center::Dc;
    use crate::session::internals::now;
    use crate::session::pacer::{Direction, Pace, Pacer, Rate};
    use crate::session::replay::{open, seal};
    use crate::session::test_dc::{SAVE_BIG_FILE_PART, TestDc};
    use crate::session::{
        AutoSleep, Known, NoRetries, RPC_RESULT, Request, Retry, RetryContext, RetryPolicy, Salt, constructor_id,
    };
    use crate::types::FileLocation;

    fn part() -> functions::upload::SaveFilePart {
        functions::upload::SaveFilePart { file_id: 1, file_part: 0, bytes: vec![0; 4] }
    }

    fn rpc_error(code: i32, message: &str) -> Result<Vec<u8>> {
        Err(Error::Rpc(RpcError::parse(code, message)))
    }

    fn count(sent: &mut tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>) -> usize {
        std::iter::from_fn(|| sent.try_recv().ok()).count()
    }

    #[tokio::test]
    async fn a_dcs_media_address_reuses_the_key_of_its_main_address() {
        let client = Client::offline();
        // Nothing listens on these ports, so a lease that tried to open a connection would fail.
        let dc = |port| Dc { id: 4, addr: ([127, 0, 0, 1], port).into(), test: false, media: false };
        let (foreign, _sent) = Session::scripted(Vec::new());
        let pool = TransferPool::default();
        pool.insert(dc(1), &foreign);
        let home = client.session();
        let lease = pool.lease(dc(2), 0, Auth::Home(&home, 1), &client.0.options, &client.0.events).await;
        assert!(lease.is_ok_and(|l| l.sessions.is_empty()));
    }

    #[test]
    fn caps_parts_in_flight_by_bytes() {
        let w = |parts, budget| workers(parts, 512 * 1024, budget);
        assert_eq!((w(1, 4 << 20), w(3, 4 << 20), w(100, 4 << 20), w(100, 2 << 20), w(0, 2 << 20)), (1, 3, 8, 4, 1));
    }

    #[test]
    fn reports_growing_progress_from_parallel_parts() {
        let mut seen = Vec::new();
        let progress = Progress::new(Some(Box::new(|done, total| seen.push((done, total)))), 2400);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| (0..100).for_each(|i| progress.add(1 + i % 5)));
            }
        });
        drop(progress);
        assert_eq!((seen.len(), seen.last().copied()), (800, Some((2400, 2400))));
        assert!(seen.windows(2).all(|w| w[0].0 < w[1].0 && w[1].1 == 2400));
    }

    #[test]
    fn a_part_gets_the_time_for_every_byte_its_connection_has_asked_for() {
        // Two 512 KiB parts at 8 KiB/s at least: an upload connection's two, or a download's one.
        let least = Duration::from_secs(128);
        assert_eq!([MIN_PART_TIMEOUT, part_timeout(512 << 10), part_timeout(1 << 20)], [least; 3]);
        // Four 512 KiB chunks on one connection, as Premium downloads put there.
        assert_eq!(part_timeout(2 << 20), Duration::from_secs(256));
    }

    #[tokio::test(start_paused = true)]
    async fn a_flood_wait_over_the_threshold_comes_back_without_sleeping() {
        let (mut session, mut sent) = Session::scripted(vec![rpc_error(420, "FLOOD_WAIT_120")]);
        let retry = Retry::new(AutoSleep::new().threshold(Duration::from_secs(60)));
        session.set_options(Options::new().retry(retry));

        let start = tokio::time::Instant::now();
        let e = invoke_part(&session, &part(), MIN_PART_TIMEOUT).await.unwrap_err();
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert!(matches!(e, Error::Rpc(e) if (e.name.as_str(), e.value) == ("FLOOD_WAIT", Some(120))));
        assert_eq!(count(&mut sent), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn parts_follow_the_flood_sleep_setting_four_times_over() {
        let (mut session, mut sent) = Session::scripted((0..5).map(|_| rpc_error(420, "FLOOD_WAIT_1")).collect());
        session.set_options(Options::new().retry(Retry::new(AutoSleep::new().tries(1))));
        let e = invoke_part(&session, &part(), MIN_PART_TIMEOUT).await.unwrap_err();
        assert!(matches!(e, Error::Rpc(e) if e.is("FLOOD_WAIT")));
        assert_eq!(count(&mut sent), 5);
    }

    #[tokio::test(start_paused = true)]
    async fn a_part_outlasts_the_floods_that_would_fail_a_request() {
        let mut replies: Vec<_> = (0..6).map(|_| rpc_error(420, "FLOOD_WAIT_2")).collect();
        replies.push(Ok(true.to_bytes()));
        let (session, mut sent) = Session::scripted(replies);
        assert!(invoke_part(&session, &part(), MIN_PART_TIMEOUT).await.unwrap());
        assert_eq!(count(&mut sent), 7);
    }

    #[tokio::test(start_paused = true)]
    async fn server_errors_are_waited_out_a_growing_while() {
        let replies = vec![
            rpc_error(500, "INTERNAL"),
            rpc_error(-503, "Timeout"),
            rpc_error(500, "WORKER_BUSY_TOO_LONG_RETRY"),
            Ok(true.to_bytes()),
        ];
        let (session, mut sent) = Session::scripted(replies);
        let start = tokio::time::Instant::now();
        assert!(invoke_part(&session, &part(), MIN_PART_TIMEOUT).await.unwrap());
        assert_eq!((start.elapsed(), count(&mut sent)), (Duration::from_secs(1 + 2 + 4), 4));
    }

    #[tokio::test]
    async fn transfers_to_one_dc_share_a_pacer_and_other_dcs_get_their_own() {
        let pool = TransferPool::default();
        let first = pool.pacer(2, Direction::Download, Rate::Even(100));
        assert!(Arc::ptr_eq(&first, &pool.pacer(2, Direction::Download, Rate::Even(100))));
        assert!(!Arc::ptr_eq(&first, &pool.pacer(4, Direction::Download, Rate::Even(100))));
        assert!(!Arc::ptr_eq(&first, &pool.pacer(2, Direction::Upload, Rate::Even(100))));
    }

    /// When each of the first `n` requests reached the session behind `sent`, in whole seconds after `start`.
    async fn seconds(
        sent: &mut tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
        start: tokio::time::Instant,
        n: usize,
    ) -> Vec<u64> {
        let mut at = Vec::new();
        while at.len() < n && sent.recv().await.is_some() {
            at.push(start.elapsed().as_secs());
        }
        at
    }

    #[tokio::test(start_paused = true)]
    async fn a_gated_part_sleeping_off_a_flood_lets_another_have_its_connection() {
        let ok = || Ok(true.to_bytes());
        let (session, mut sent) = Session::scripted(vec![rpc_error(420, "FLOOD_WAIT_3"), ok(), ok()]);
        let start = tokio::time::Instant::now();
        let pace = Pace { pacer: None, bytes: 0, gated: true };
        let send = |file_part| {
            let session = &session;
            async move {
                let part = functions::upload::SaveFilePart { file_id: 1, file_part, bytes: vec![0; 4] };
                invoke_paced_part(session, &part, MIN_PART_TIMEOUT, pace).await
            }
        };
        let (saved, sent_at) = tokio::join!(try_join_all((0..2).map(send)), seconds(&mut sent, start, 3));
        assert_eq!(saved.unwrap(), vec![true.to_bytes(); 2]);
        // Part 1 waits for the connection only while part 0 is out, not while it sleeps.
        assert_eq!(sent_at, [0, 0, 3]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_flood_on_one_paced_part_holds_back_only_that_part() {
        const PART: u64 = 512 << 10;
        let ok = || Ok(true.to_bytes());
        let (session, mut sent) = Session::scripted(vec![rpc_error(420, "FLOOD_WAIT_3"), ok(), ok(), ok(), ok()]);
        // A part a second.
        let pacer = Arc::new(Pacer::new(Rate::Even(PART)));
        let start = tokio::time::Instant::now();
        let pace = Pace { pacer: Some(&pacer), bytes: PART, gated: false };
        let send = |file_part| {
            let session = &session;
            async move {
                let part = functions::upload::SaveFilePart { file_id: 1, file_part, bytes: vec![0; PART as usize] };
                invoke_paced_part(session, &part, MIN_PART_TIMEOUT, pace).await
            }
        };
        let sent_at = seconds(&mut sent, start, 5);
        let (saved, sent_at) = tokio::join!(try_join_all((0..4).map(send)), sent_at);
        assert_eq!(saved.unwrap(), vec![true.to_bytes(); 4]);
        // Part 0 is told to wait 3 s; parts 1 to 3 go in their turns meanwhile, and part 0 again after its wait, in
        // the turn after part 3's: a resend takes its bytes again.
        assert_eq!(sent_at, [0, 1, 2, 3, 4]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_pacer_times_the_resends_of_a_part_refused_for_the_quota() {
        const PART: u64 = 512 << 10;
        let ok = || Ok(true.to_bytes());
        let refusals = |name, n| std::iter::repeat_with(move || rpc_error(420, name)).take(n).chain([ok()]).collect();
        // One part's resend goes long before its FLOOD_WAIT is over. A longer wait is slept.
        // Nine refusals within one wait are one failure to the policy, which allows four.
        for (name, n, from, to) in [
            ("FLOOD_WAIT_3", 1, Duration::from_millis(20), Duration::from_millis(25)),
            ("FLOOD_PREMIUM_WAIT_3", 1, Duration::from_millis(20), Duration::from_millis(25)),
            ("FLOOD_WAIT_30", 1, Duration::from_secs(30), Duration::from_secs(31)),
            ("FLOOD_WAIT_6", 9, Duration::from_secs(3), Duration::from_secs(6)),
        ] {
            let (mut session, mut sent) = Session::scripted(refusals(name, n));
            session.set_options(Options::new().retry(Retry::new(AutoSleep::new().tries(1))));
            let pacer = Arc::new(Pacer::new(Rate::Windows { user: false }));
            let pace = Pace { pacer: Some(&pacer), bytes: PART, gated: false };
            let start = tokio::time::Instant::now();
            invoke_paced_part(&session, &part(), MIN_PART_TIMEOUT, pace).await.unwrap();
            assert!((from..to).contains(&start.elapsed()), "{name}: {:?}", start.elapsed());
            assert_eq!(count(&mut sent), n + 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_premium_wait_holds_the_other_parts_too() {
        const PART: u64 = 512 << 10;
        let replies = vec![rpc_error(420, "FLOOD_PREMIUM_WAIT_9"), Ok(true.to_bytes())];
        let (mut session, _sent) = Session::scripted(replies);
        session.set_options(Options::new().retry(Retry::new(NoRetries)));
        let pacer = Arc::new(Pacer::new(Rate::Windows { user: true }));
        let pace = || Pace { pacer: Some(&pacer), bytes: PART, gated: false };
        let start = tokio::time::Instant::now();
        assert!(invoke_paced_part(&session, &part(), MIN_PART_TIMEOUT, pace()).await.is_err());
        assert_eq!(start.elapsed(), Duration::ZERO);
        invoke_paced_part(&session, &part(), MIN_PART_TIMEOUT, pace()).await.unwrap();
        assert_eq!(start.elapsed(), Duration::from_secs(9));
    }

    #[tokio::test(start_paused = true)]
    async fn server_errors_are_given_up_on_after_a_minute() {
        let (session, mut sent) = Session::scripted((0..7).map(|_| rpc_error(500, "INTERNAL")).collect());
        let start = tokio::time::Instant::now();
        let e = invoke_part(&session, &part(), MIN_PART_TIMEOUT).await.unwrap_err();
        assert!(matches!(e, Error::Rpc(e) if e.code == 500));
        assert_eq!((start.elapsed(), count(&mut sent)), (Duration::from_secs(1 + 2 + 4 + 8 + 16 + 32), 7));
    }

    #[tokio::test(start_paused = true)]
    async fn a_cdn_part_hands_a_server_error_over_at_once() {
        let (session, mut sent) = Session::scripted(vec![rpc_error(500, "INTERNAL")]);
        assert!(matches!(invoke_cdn_part(&session, &part(), MIN_PART_TIMEOUT).await, Err(Error::Rpc(_))));
        assert_eq!(count(&mut sent), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_part_that_times_out_restarts_its_connection_and_goes_again() {
        // Never answers the first request, as a connection the server went quiet on; answers the rest.
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel::<Request>();
        tokio::spawn(async move {
            let Some(lost) = rx.recv().await else { return };
            while let Some(request) = rx.recv().await {
                let _ = request.answer.send(Ok(true.to_bytes()));
            }
            drop(lost);
        });
        let session = Session::local(requests);
        let start = tokio::time::Instant::now();
        assert!(invoke_part(&session, &part(), MIN_PART_TIMEOUT).await.unwrap());
        assert!((MIN_PART_TIMEOUT..MIN_PART_TIMEOUT + Duration::from_secs(1)).contains(&start.elapsed()));
        assert!(session.control.take_restart(), "the part went again on the same connection");
    }

    #[tokio::test(start_paused = true)]
    async fn a_part_moved_to_a_new_connection_waits_there_only_what_is_left_of_its_timeout() {
        // Never answers the first three sends, as connections the server went quiet on; answers the fourth.
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel::<Request>();
        let (log, mut came) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut lost = Vec::new();
            while let Some(request) = rx.recv().await {
                let _ = log.send(tokio::time::Instant::now());
                if lost.len() < 3 {
                    lost.push(request);
                } else {
                    let _ = request.answer.send(Ok(true.to_bytes()));
                }
            }
        });
        let session = Session::local(requests);
        let control = Arc::clone(&session.control);
        // 100 s in, the connection drops for another reason and comes back at once: the part goes on to the new one.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(100)).await;
            control.dropped();
            control.came_up();
        });
        let start = tokio::time::Instant::now();
        assert!(invoke_part(&session, &part(), MIN_PART_TIMEOUT).await.unwrap());
        let sent: Vec<u64> = std::iter::from_fn(|| came.try_recv().ok()).map(|at| (at - start).as_secs()).collect();
        // Timed out at 128 s, 28 s into the new connection: sent again for the 100 s left of a whole timeout there,
        // then that connection is restarted, not 128 s more on. That first timeout wasn't counted, so the part still
        // gets its last whole try after the second restart.
        assert_eq!(sent, [0, 128, 228, 356]);
        assert!(session.control.take_restart(), "the new connection was never restarted");
    }

    type Asked = (&'static str, u32, Option<Duration>, bool);
    struct Record(Arc<Mutex<Vec<Asked>>>);

    impl RetryPolicy for Record {
        fn should_retry(&self, ctx: &RetryContext<'_>) -> ControlFlow<(), Duration> {
            self.0.lock().unwrap().push((ctx.request, ctx.fail_count, ctx.flood_wait, ctx.file_part));
            ControlFlow::Break(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cdn_floods_reach_the_policy_capped_and_not_as_file_parts() {
        let seen = Arc::default();
        let flood = || rpc_error(420, "FLOOD_WAIT_300");
        let (mut session, _sent) = Session::scripted(vec![flood(), flood()]);
        session.set_options(Options::new().retry(Retry::new(Record(Arc::clone(&seen)))));
        let _ = invoke_part(&session, &part(), MIN_PART_TIMEOUT).await;
        let _ = invoke_cdn_part(&session, &part(), MIN_PART_TIMEOUT).await;
        let name = "upload.saveFilePart";
        let expected = [(name, 1, Some(Duration::from_secs(300)), true), (name, 1, Some(MAX_CDN_FLOOD_WAIT), false)];
        assert_eq!(*seen.lock().unwrap(), expected);
    }

    #[tokio::test(start_paused = true)]
    async fn the_policy_hears_of_every_failure_of_a_part() {
        let seen = Arc::default();
        let replies = vec![rpc_error(500, "INTERNAL"), rpc_error(500, "INTERNAL"), Ok(true.to_bytes())];
        let (mut session, _sent) = Session::scripted(replies);
        session.set_options(Options::new().retry(Retry::new(Record(Arc::clone(&seen)))));
        assert!(invoke_part(&session, &part(), MIN_PART_TIMEOUT).await.unwrap());
        let asked: Vec<u32> = seen.lock().unwrap().iter().map(|a| a.1).collect();
        assert_eq!(asked, [1, 2]);
    }

    #[tokio::test(start_paused = true)]
    async fn no_retries_sends_a_part_once_whatever_it_fails_with() {
        let (mut session, mut sent) = Session::scripted(vec![rpc_error(500, "INTERNAL")]);
        session.set_options(Options::new().retry(Retry::new(NoRetries)));
        assert!(matches!(invoke_part(&session, &part(), MIN_PART_TIMEOUT).await, Err(Error::Rpc(_))));
        assert_eq!(count(&mut sent), 1);

        // Never answers, so the part times out: no fresh connection and no second send.
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel::<Request>();
        let held = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Some(request) = rx.recv().await {
                held.push(request);
            }
            held.len()
        });
        let mut session = Session::local(requests);
        session.set_options(Options::new().retry(Retry::new(NoRetries)));
        assert!(matches!(invoke_part(&session, &part(), MIN_PART_TIMEOUT).await, Err(Error::Timeout)));
        assert!(!session.control.take_restart());
        drop(session);
        assert_eq!(held.await.unwrap(), 1);
    }

    #[tokio::test]
    async fn parts_that_timed_out_together_restart_their_connection_once() {
        let (requests, _rx) = tokio::sync::mpsc::unbounded_channel::<Request>();
        let session = Session::local(requests);
        let control = &session.control;
        let sent_at = session.reconnects();
        // Parts that went out on one connection time out one after another: the first asks for the restart, the
        // next before the task has taken it up.
        session.restart_since(sent_at).unwrap();
        session.restart_since(sent_at).unwrap();
        assert!(control.take_restart());
        // One more between the task taking it and dropping the connection: the reconnect's first attempt takes it.
        session.restart_since(sent_at).unwrap();
        control.dropped();
        control.take_restart();
        // One while the reconnect is still connecting is refused, and so is one after it is back.
        session.restart_since(sent_at).unwrap();
        assert!(!control.take_restart(), "a second reconnect for the same dead connection");
        // A part sent on the new connection still has it restarted.
        session.restart_since(session.reconnects()).unwrap();
        assert!(control.take_restart());
    }

    #[tokio::test(start_paused = true)]
    async fn a_part_on_a_slow_uplink_waits_for_its_answer() {
        // The socket takes up to 1 MiB at once and gets it to the server at MIN_RATE; the server answers a part only
        // once all of it has arrived, about 64 s after it was written, and sends nothing before that.
        let dc = TestDc::start([5; 256], false).await;
        let serve = dc.acceptor();
        let factory = move |_: std::net::SocketAddr| {
            let (link, far) = SlowLink::new(1 << 20, 1, MIN_RATE as usize);
            serve(far);
            async move { Ok::<_, std::io::Error>(link) }
        };
        let options = Options::new().transport(Transport::Intermediate).connection_factory(factory);
        let key = Known { key: [5; 256], salt: Salt::default(), made: None };
        let session =
            Session::connect_transfer(dc.dc(2), Some(key), None, &options, Arc::default(), None, 1).await.unwrap();
        let bytes = vec![0; 512 << 10];
        let part = functions::upload::SaveBigFilePart { file_id: 1, file_part: 0, file_total_parts: 1, bytes };
        let start = tokio::time::Instant::now();
        assert!(invoke_part(&session, &part, part_timeout(512 << 10)).await.unwrap());
        let took = start.elapsed();
        assert!((Duration::from_secs(64)..Duration::from_secs(70)).contains(&took), "{took:?}");
        // Sent once, on the first connection: never dropped as dead.
        let parts = dc.seen().into_iter().filter(|s| s.ids.contains(&SAVE_BIG_FILE_PART)).map(|s| s.connection);
        assert_eq!(parts.collect::<Vec<_>>(), [1]);
    }

    /// When each connection opened, and the handle to how fast its link drains.
    type Opened = Arc<Mutex<Vec<(tokio::time::Instant, Arc<AtomicUsize>)>>>;

    /// A transfer session on `dc` over in-memory links of `room` bytes that drain `rate` bytes a second.
    async fn linked(dc: &TestDc, room: usize, rate: usize) -> (Session, Opened) {
        let opened = Opened::default();
        let (serve, log) = (dc.acceptor(), Arc::clone(&opened));
        let factory = move |_: std::net::SocketAddr| {
            let (link, far) = SlowLink::new(room, 1, rate);
            log.lock().unwrap().push((tokio::time::Instant::now(), link.rate()));
            serve(far);
            async move { Ok::<_, std::io::Error>(link) }
        };
        let options = Options::new().transport(Transport::Intermediate).connection_factory(factory);
        let key = Known { key: [5; 256], salt: Salt::default(), made: None };
        let session =
            Session::connect_transfer(dc.dc(2), Some(key), None, &options, Arc::default(), None, 1).await.unwrap();
        (session, opened)
    }

    fn big_part(file_part: i32, len: usize) -> functions::upload::SaveBigFilePart {
        functions::upload::SaveBigFilePart { file_id: 1, file_part, file_total_parts: 201, bytes: vec![0; len] }
    }

    /// 200 parts of 32 KiB, 20 at a time, each answered once it is in: 6.25 MiB, 800 s of history at MIN_RATE.
    async fn answered_parts(session: &Session) {
        for round in 0..10 {
            let parts: Vec<_> = (0..20).map(|i| big_part(round * 20 + i, 32 << 10)).collect();
            let done = try_join_all(parts.iter().map(|p| invoke_part(session, p, MIN_PART_TIMEOUT))).await.unwrap();
            assert!(done.into_iter().all(|saved| saved));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_gone_quiet_after_many_parts_is_dropped_within_its_last_parts_time() {
        let dc = TestDc::start([5; 256], false).await;
        let (session, opened) = linked(&dc, 1 << 20, 1 << 20).await;
        let start = opened.lock().unwrap()[0].0;
        answered_parts(&session).await;
        // The acks for those answers go out within ACK_EVERY (15 s) and the next ping at PING_EVERY (60 s): the part
        // goes after the one and its watch ends before the other, so no other write moves it.
        assert!(start.elapsed() < Duration::from_secs(15), "{:?}", start.elapsed());
        tokio::time::sleep_until(start + Duration::from_secs(16)).await;
        dc.mute();
        let sent = tokio::time::Instant::now();
        let last = big_part(200, 32 << 10);
        let _ = tokio::time::timeout(Duration::from_secs(60), invoke_part(&session, &last, MIN_PART_TIMEOUT)).await;
        let opened: Vec<_> = opened.lock().unwrap().iter().map(|o| o.0).collect();
        assert!(opened.len() > 1, "a connection that went quiet was never dropped");
        // Only the last part isn't known to have arrived: 32 KiB, 4 s at MIN_RATE. Probed at the first tick (1 s)
        // after 10 s more, dropped at the first tick after 20 s from the probe: 36 s, then up to 0.5 s of reconnect
        // jitter. Not the 200 parts before it, which would put it 800 s out.
        let dropped = opened[1] - sent;
        assert!((Duration::from_secs(36)..Duration::from_secs(37)).contains(&dropped), "{dropped:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_that_stops_taking_bytes_after_many_parts_fails_the_write_within_its_buffers_time() {
        let dc = TestDc::start([5; 256], false).await;
        let (session, opened) = linked(&dc, 256 << 10, 1 << 20).await;
        answered_parts(&session).await;
        // The link stops draining, as a peer that went away: what is in the buffer stays there.
        opened.lock().unwrap()[0].1.store(0, Ordering::Relaxed);
        let sent = tokio::time::Instant::now();
        let last = big_part(200, 512 << 10);
        let saving = invoke_part(&session, &last, part_timeout(512 << 10));
        let _ = tokio::time::timeout(Duration::from_secs(70), saving).await;
        let opened: Vec<_> = opened.lock().unwrap().iter().map(|o| o.0).collect();
        assert!(opened.len() > 1, "a write the peer took nothing of never failed");
        // The buffer took about 256 KiB of the part, 32 s at MIN_RATE, then nothing for WRITE_STALL (20 s): 52 s, and
        // up to 0.5 s of reconnect jitter.
        let failed = opened[1] - sent;
        assert!((Duration::from_secs(51)..Duration::from_secs(54)).contains(&failed), "{failed:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_part_with_server_errors_behind_it_still_sleeps_off_every_flood_wait() {
        let mut replies = vec![rpc_error(500, "INTERNAL"), rpc_error(500, "INTERNAL")];
        replies.extend((0..20).map(|_| rpc_error(420, "FLOOD_WAIT_1")));
        replies.push(Ok(true.to_bytes()));
        let (session, mut sent) = Session::scripted(replies);
        // AutoSleep gives a part 20 waits; the two server errors don't use any of them up.
        assert!(invoke_part(&session, &part(), MIN_PART_TIMEOUT).await.unwrap());
        assert_eq!(count(&mut sent), 23);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lease_goes_on_with_the_connections_that_opened() {
        let client = Client::offline();
        // Every new connection is refused: the one already open has to carry the lease, and carries it at once.
        let (options, dials) = failing_dials(std::io::ErrorKind::ConnectionRefused);
        let dc = Dc { id: 4, addr: ([127, 0, 0, 1], 1).into(), test: false, media: false };
        let (open, _sent) = Session::scripted(Vec::new());
        // Without a key nothing would be dialed.
        let open = Session { auth_key: [7; 256], ..open };
        let pool = TransferPool::default();
        pool.insert(dc, &open);
        let home = client.session();
        let events = client.0.events.record();
        let start = tokio::time::Instant::now();
        let lease = pool.lease(dc, 3, Auth::Home(&home, 1), &options, &client.0.events).await.unwrap();
        assert_eq!(lease.sessions.len(), 1);
        assert_eq!((start.elapsed(), dials.load(Ordering::SeqCst)), (Duration::ZERO, 2));
        // Each connection that failed to open is reported, though the lease went on without it.
        let failed = events.try_iter().filter(|e| matches!(e, ClientEvent::ConnectFailed { dc: 4, .. })).count();
        assert_eq!(failed, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lease_goes_on_at_once_when_one_of_its_new_connections_opened() {
        let (dials, held) = (Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new(Vec::new())));
        let (dialed, keep) = (Arc::clone(&dials), Arc::clone(&held));
        // Only the second dial gets through.
        let factory = move |_: std::net::SocketAddr| {
            let opens = dialed.fetch_add(1, Ordering::SeqCst) == 1;
            let (ours, theirs) = tokio::io::duplex(1 << 16);
            keep.lock().unwrap().push(theirs);
            async move { if opens { Ok(ours) } else { Err(std::io::Error::from(std::io::ErrorKind::ConnectionRefused)) } }
        };
        let options = Options::new().transport(Transport::Intermediate).connection_factory(factory);
        let dc = Dc { id: 4, addr: ([127, 0, 0, 1], 1).into(), test: false, media: false };
        let pool = TransferPool::default();
        pool.insert(dc, &Session { auth_key: [7; 256], ..Session::offline() });
        let start = tokio::time::Instant::now();
        let lease = pool.lease(dc, 3, Auth::Home(&Session::offline(), 1), &options, &Arc::default()).await;
        assert_eq!(lease.map(|l| l.sessions.len()).ok(), Some(1));
        assert_eq!((start.elapsed(), dials.load(Ordering::SeqCst)), (Duration::ZERO, 3));
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_cdn_is_given_up_on_at_once_and_any_other_dc_is_dialed_again() {
        let dc = Dc { id: 4, addr: ([127, 0, 0, 1], 1).into(), test: false, media: false };
        let (cdn_key, home) = (PublicKey::test(), Session::offline());
        let cases = [(Auth::Cdn(&cdn_key), 1, 0), (Auth::Home(&home, 1), 3, 3)];
        for (auth, tries, paused) in cases {
            // With a key for the DC already, and with one still to make.
            for keyed in [true, false] {
                let (options, dials) = failing_dials(std::io::ErrorKind::ConnectionRefused);
                let pool = TransferPool::default();
                if keyed {
                    pool.insert(dc, &Session { auth_key: [7; 256], ..Session::offline() });
                }
                let start = tokio::time::Instant::now();
                assert!(matches!(pool.lease(dc, 1, auth, &options, &Arc::default()).await, Err(Error::Io(_))));
                assert_eq!(dials.load(Ordering::SeqCst), tries, "keyed: {keyed}");
                assert_eq!(start.elapsed(), Duration::from_secs(paused), "keyed: {keyed}");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_lease_tries_a_connect_that_timed_out_again() {
        // The first dial never gets through, as to an address that drops the SYN; the next one does.
        let (dials, held) = (Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new(Vec::new())));
        let (dialed, keep) = (Arc::clone(&dials), Arc::clone(&held));
        let factory = move |_: std::net::SocketAddr| {
            let first = dialed.fetch_add(1, Ordering::SeqCst) == 0;
            let (ours, theirs) = tokio::io::duplex(1 << 16);
            keep.lock().unwrap().push(theirs);
            async move {
                if first {
                    std::future::pending::<()>().await;
                }
                Ok::<_, std::io::Error>(ours)
            }
        };
        let options = Options::new().transport(Transport::Intermediate).connection_factory(factory);
        let dc = Dc { id: 4, addr: ([127, 0, 0, 1], 1).into(), test: false, media: false };
        let pool = TransferPool::default();
        // Its request channel is closed, so the slot keeps only its key (a real one: the placeholder never dials).
        pool.insert(dc, &Session { auth_key: [7; 256], ..Session::offline() });
        let lease = pool.lease(dc, 1, Auth::Home(&Session::offline(), 1), &options, &Arc::default()).await;
        assert_eq!(lease.map(|l| l.sessions.len()).ok(), Some(1), "a connect that timed out failed the lease");
        assert_eq!(dials.load(Ordering::SeqCst), 2);
    }

    /// Answers every `upload.getFile` that comes on `stream`, under `key`, with a file of `bytes`.
    async fn serve_file(mut stream: tokio::io::DuplexStream, key: [u8; 256], bytes: &'static [u8]) -> Option<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        const GET_FILE: u32 = <functions::upload::GetFile as Identifiable>::CONSTRUCTOR_ID;
        let file =
            types::upload::File { r#type: base::storage::FileType::FilePartial, mtime: 0, bytes: bytes.to_vec() };
        let file = base::upload::File::File(Box::new(file)).to_bytes();
        let key_id = mtproto::auth_key_id(&key);
        let (mut framing, mut buf) = (Framing::new(Transport::Intermediate), RecvBuf::default());
        let mut answered = 0i32;
        stream.read_exact(&mut [0; 4]).await.ok()?;
        loop {
            let mut packet = loop {
                if let Some(packet) = framing.decode(&mut buf).ok()? {
                    break packet;
                }
                if stream.read_buf(buf.make_room()).await.ok()? == 0 {
                    return None;
                }
            };
            let (session_id, outer_id, body) = open(&key, &key_id, &mut packet)?;
            let messages: Vec<(i64, Option<u32>)> = match constructor_id(body) {
                Some(msg_container::ID) => {
                    msg_container::parse(body).ok()?.iter().map(|m| (m.msg_id, constructor_id(m.body))).collect()
                }
                id => vec![(outer_id, id)],
            };
            for (req_msg_id, id) in messages {
                if id != Some(GET_FILE) {
                    continue;
                }
                let msg_id = ((now() << 32) | 1) + 4 * i64::from(answered);
                let result = [&RPC_RESULT.to_le_bytes()[..], &req_msg_id.to_le_bytes(), &file].concat();
                let mut framed = vec![0; Framing::ROOM];
                framed.extend_from_slice(&seal(&key, &key_id, &session_id, msg_id, answered * 2 + 1, &result));
                let start = framing.frame(&mut framed);
                stream.write_all(&framed[start..]).await.ok()?;
                answered += 1;
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_download_goes_on_after_a_refused_connect() {
        const KEY: [u8; 256] = [7; 256];
        let dials = Arc::new(AtomicUsize::new(0));
        let dialed = Arc::clone(&dials);
        let factory = move |_: std::net::SocketAddr| {
            let refused = dialed.fetch_add(1, Ordering::SeqCst) == 0;
            async move {
                if refused {
                    return Err(std::io::Error::from(std::io::ErrorKind::ConnectionRefused));
                }
                let (ours, theirs) = tokio::io::duplex(1 << 16);
                tokio::spawn(serve_file(theirs, KEY, b"hi"));
                Ok(ours)
            }
        };
        let (mut client, _sent) = Client::scripted_raw(Vec::new());
        Arc::get_mut(&mut client.0).unwrap().options.connection_factory = Some(Arc::new(factory));
        // Only the key stays in the pool, so the download has to dial.
        client.0.transfers.insert(client.dc(4).unwrap(), &Session { auth_key: KEY, ..Session::offline() });
        let location = types::InputDocumentFileLocation {
            id: 1,
            access_hash: 2,
            file_reference: Vec::new(),
            thumb_size: String::new(),
        };
        let location = base::InputFileLocation::InputDocumentFileLocation(Box::new(location));
        let start = tokio::time::Instant::now();
        let file = client.download_media(FileLocation { location, dc_id: Some(4), file_size: Some(2) }).await;
        assert_eq!(file.unwrap(), b"hi");
        assert_eq!(dials.load(Ordering::SeqCst), 2);
        assert!((Duration::from_secs(1)..Duration::from_secs(2)).contains(&start.elapsed()), "{:?}", start.elapsed());
    }

    /// Options whose every dial fails with `kind`, and how many dials there were.
    fn failing_dials(kind: std::io::ErrorKind) -> (Options, Arc<AtomicUsize>) {
        let dials = Arc::new(AtomicUsize::new(0));
        let dialed = Arc::clone(&dials);
        let factory = move |_: std::net::SocketAddr| {
            dialed.fetch_add(1, Ordering::SeqCst);
            async move { Err::<tokio::io::DuplexStream, _>(std::io::Error::from(kind)) }
        };
        (Options::new().transport(Transport::Intermediate).connection_factory(factory), dials)
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_failed_connect_is_dialed_again_and_only_three_times() {
        use std::io::ErrorKind::{ConnectionRefused, InvalidData, NetworkUnreachable};
        let dc = Dc { id: 4, addr: ([127, 0, 0, 1], 1).into(), test: false, media: false };
        let cases = [
            (ConnectionRefused, true, 3, 3),
            (NetworkUnreachable, true, 3, 3),
            // Not about connecting: a proxy or server that answered with something else.
            (InvalidData, true, 1, 0),
            // A policy that turns a transfer's own retries off.
            (ConnectionRefused, false, 1, 0),
        ];
        for (kind, own, tries, paused) in cases {
            let (mut options, dials) = failing_dials(kind);
            if !own {
                options = options.retry(Retry::new(NoRetries));
            }
            let pool = TransferPool::default();
            pool.insert(dc, &Session { auth_key: [7; 256], ..Session::offline() });
            let start = tokio::time::Instant::now();
            let lease = pool.lease(dc, 1, Auth::Home(&Session::offline(), 1), &options, &Arc::default()).await;
            assert!(matches!(&lease, Err(Error::Io(e)) if e.kind() == kind), "{kind:?}");
            assert_eq!(dials.load(Ordering::SeqCst), tries, "{kind:?}");
            assert_eq!(start.elapsed(), Duration::from_secs(paused), "{kind:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn close_all_ends_the_pause_before_the_next_dial() {
        let (options, dials) = failing_dials(std::io::ErrorKind::ConnectionRefused);
        let dc = Dc { id: 4, addr: ([127, 0, 0, 1], 1).into(), test: false, media: false };
        let (pool, home, events) = (TransferPool::default(), Session::offline(), Arc::default());
        pool.insert(dc, &Session { auth_key: [7; 256], ..Session::offline() });
        let start = tokio::time::Instant::now();
        let close = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            pool.close_all();
        };
        let (lease, ()) = tokio::join!(pool.lease(dc, 1, Auth::Home(&home, 1), &options, &events), close);
        assert!(matches!(lease, Err(Error::Disconnected)));
        assert_eq!((start.elapsed(), dials.load(Ordering::SeqCst)), (Duration::from_millis(500), 1));
    }

    #[tokio::test]
    async fn a_key_exchange_on_a_media_address_negates_the_dc() {
        let dc = TestDc::start([5; 256], false).await;
        let options = Options::new().transport(Transport::Intermediate);
        for (n, media) in [(1, dc.dc(4).media(true)), (2, dc.dc(4).test(true).media(true))] {
            Session::connect_transfer(media, None, None, &options, Arc::default(), None, n).await.unwrap();
        }
        assert_eq!(dc.handshakes(), [(1, -4, false), (2, -10004, false)]);
    }

    #[tokio::test]
    async fn a_media_lease_makes_the_key_on_the_main_address_and_temporary_keys_on_its_own() {
        use crate::session::test_dc::IMPORT_AUTHORIZATION;
        let dc = TestDc::start([5; 256], false).await;
        let export = types::auth::ExportedAuthorization { id: 1, bytes: vec![1] };
        let export = base::auth::ExportedAuthorization::ExportedAuthorization(Box::new(export)).to_bytes();
        let (home, _sent) = Session::scripted(vec![Ok(export)]);
        let init = crate::session::init_connection(1, &Options::default(), functions::help::GetNearestDc {});
        let home = Session { pfs: Some(Arc::from(init.to_bytes())), ..home };
        let options = Options::new().transport(Transport::Intermediate);
        let pool = TransferPool::default();
        let (main, media) = (dc.dc(4), dc.dc(4).media(true));
        let lease = pool.lease_keyed_at(main, media, 2, Auth::Home(&home, 1), &options, &Arc::default()).await.unwrap();
        for session in &lease.sessions {
            session.invoke(&functions::Ping { ping_id: 1 }).await.unwrap();
        }
        // Connection 1 is on the main address: the permanent key, the import and its own temporary key. The two
        // media connections only make temporary keys, with the DC's id negated.
        let mut handshakes = dc.handshakes();
        handshakes.sort();
        assert_eq!(handshakes, [(1, 4, false), (1, 4, true), (2, -4, true), (3, -4, true)]);
        let imports = dc.seen().into_iter().filter(|s| s.ids.contains(&IMPORT_AUTHORIZATION)).map(|s| s.connection);
        assert_eq!(imports.collect::<Vec<_>>(), [1]);
        assert_eq!(lease.sessions.len(), 2);
    }

    #[tokio::test]
    async fn close_all_fails_leased_connections_and_empties_the_pool() {
        let dc = TestDc::start([5; 256], false).await;
        let export = types::auth::ExportedAuthorization { id: 1, bytes: vec![1] };
        let export = base::auth::ExportedAuthorization::ExportedAuthorization(Box::new(export)).to_bytes();
        let (home, _sent) = Session::scripted(vec![Ok(export)]);
        let options = Options::new().transport(Transport::Intermediate);
        let pool = TransferPool::default();
        let lease = pool.lease(dc.dc(4), 1, Auth::Home(&home, 1), &options, &Arc::default()).await.unwrap();
        let ping = functions::Ping { ping_id: 1 };
        assert!(lease.sessions[0].invoke(&ping).await.is_ok());

        pool.close_all();
        assert!(matches!(lease.sessions[0].invoke(&ping).await, Err(Error::Disconnected)));
        assert!(pool.slots.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_lease_opening_during_close_all_is_closed_too() {
        let client = Client::offline();
        // Nothing listens here, and the lease wants one connection more than there is.
        let dc = Dc { id: 4, addr: ([127, 0, 0, 1], 1).into(), test: false, media: false };
        let (foreign, _sent) = Session::scripted(Vec::new());
        let pool = Arc::new(TransferPool::default());
        pool.insert(dc, &foreign);
        let slot = pool.slots.lock().unwrap()[&(4, false)].clone();
        let opening = slot.opening.lock().await;
        let lease = tokio::spawn({
            let (pool, home, options, events) =
                (pool.clone(), client.session(), client.0.options.clone(), client.0.events.clone());
            async move { pool.lease(dc, 2, Auth::Home(&home, 1), &options, &events).await.map(|l| l.sessions.len()) }
        });
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        pool.close_all();
        drop(opening);
        assert!(matches!(lease.await.unwrap(), Err(Error::Disconnected)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_lease_the_open_connections_serve_doesnt_wait_for_one_that_is_dialing() {
        let client = Client::offline();
        let dc = Dc { id: 4, addr: ([127, 0, 0, 1], 1).into(), test: false, media: false };
        let (open, _sent) = Session::scripted(Vec::new());
        let pool = TransferPool::default();
        pool.insert(dc, &open);
        let slot = pool.slots.lock().unwrap()[&(4, false)].clone();
        // Held for as long as a lease opens its connections.
        let _opening = slot.opening.lock().await;
        let home = client.session();
        let lease = pool.lease(dc, 1, Auth::Home(&home, 1), &client.0.options, &client.0.events);
        let lease = tokio::time::timeout(Duration::from_secs(60), lease).await.expect("waited for the other lease");
        assert_eq!(lease.unwrap().sessions.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_that_never_opens_holds_the_others_up_for_3_seconds() {
        let (dials, held) = (Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new(Vec::new())));
        // The first of the four never gets through, as when the server drops its SYN; the others open at once.
        let factory = move |_: std::net::SocketAddr| {
            let lost = dials.fetch_add(1, Ordering::SeqCst) == 0;
            let (ours, theirs) = tokio::io::duplex(1 << 16);
            held.lock().unwrap().push(theirs);
            async move {
                if lost {
                    std::future::pending::<()>().await;
                }
                Ok::<_, std::io::Error>(ours)
            }
        };
        let options = Options::new().transport(Transport::Intermediate).connection_factory(factory);
        let dc = Dc { id: 4, addr: ([127, 0, 0, 1], 1).into(), test: false, media: false };
        let client = Client::offline();
        let events = client.0.events.record();
        let pool = TransferPool::default();
        pool.insert(dc, &Session { auth_key: [7; 256], ..Session::offline() });
        let start = tokio::time::Instant::now();
        let home = Session::offline();
        let lease = pool.lease(dc, 4, Auth::Home(&home, 1), &options, &client.0.events).await.unwrap();
        assert_eq!((lease.sessions.len(), start.elapsed()), (3, Duration::from_secs(3)));
        let failed = events.try_iter().filter(|e| matches!(e, ClientEvent::ConnectFailed { dc: 4, .. })).count();
        assert_eq!(failed, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_part_a_new_temporary_key_failed_goes_again_but_not_on_a_closed_connection() {
        // What `Runner::resend_pending` answers the requests of the old key with, the session going on.
        let replies = || vec![Err(Error::Disconnected), Ok(true.to_bytes())];
        let (session, mut sent) = Session::scripted(replies());
        assert!(invoke_part(&session, &part(), MIN_PART_TIMEOUT).await.unwrap());
        assert_eq!(count(&mut sent), 2);

        let (session, mut sent) = Session::scripted(replies());
        session.close();
        assert!(matches!(invoke_part(&session, &part(), MIN_PART_TIMEOUT).await, Err(Error::Disconnected)));
        assert_eq!(count(&mut sent), 1);
    }

    /// A session on DC 4's key that takes one request, ends as the runner does when the DC lost that key, and only
    /// then answers it with `answer`; `before` runs just ahead of that.
    fn losing_its_key(answer: Error, before: impl FnOnce() + Send + 'static) -> Session {
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel::<Request>();
        let session = Session { auth_key: [7; 256], ..Session::local(requests) };
        let control = Arc::clone(&session.control);
        tokio::spawn(async move {
            let Some(request) = rx.recv().await else { return };
            before();
            control.end(404);
            drop(rx);
            let _ = request.answer.send(Err(answer));
        });
        session
    }

    #[tokio::test(start_paused = true)]
    async fn every_part_of_every_download_goes_on_under_a_new_key() {
        const CHUNK: usize = 512 << 10;
        // The part in flight gets the 404, or `Disconnected` when it went out on an earlier connection.
        for answer in [Error::Transport(404), Error::Disconnected] {
            let client = Client::offline();
            let dc = client.dc(4).unwrap();
            let file =
                types::upload::File { r#type: base::storage::FileType::FilePartial, mtime: 0, bytes: vec![1; CHUNK] };
            let file = base::upload::File::File(Box::new(file)).to_bytes();
            let (fresh, _sent) = Session::scripted((0..32).map(|_| Ok(file.clone())).collect());
            let fresh = Session { auth_key: [8; 256], ..fresh };
            // The new key is in the pool by then, as when a third transfer has already made it: nothing is dialed.
            // The pool holds its connections weakly, so `fresh` stays here too, as the third transfer's lease would.
            let (pool, made) = (client.clone(), fresh.clone());
            let lost = losing_its_key(answer, move || {
                pool.0.transfers.forget(dc);
                (0..8).for_each(|_| pool.0.transfers.insert(dc, &made));
            });
            // One connection to both downloads, so all their parts but the first wait at its gate when it ends.
            (0..8).for_each(|_| client.0.transfers.insert(dc, &lost));
            let download = |id| {
                let location = types::InputDocumentFileLocation {
                    id,
                    access_hash: 2,
                    file_reference: Vec::new(),
                    thumb_size: String::new(),
                };
                let location = base::InputFileLocation::InputDocumentFileLocation(Box::new(location));
                client.download_media(FileLocation { location, dc_id: Some(4), file_size: Some(16 * CHUNK as i64) })
            };
            let (one, two) = (download(1), download(2));
            let (one, two) = tokio::join!(async { one.await }, async { two.await });
            assert_eq!((one.unwrap().len(), two.unwrap().len()), (16 * CHUNK, 16 * CHUNK));
        }
    }

    #[tokio::test]
    async fn no_retries_sends_a_call_once_when_the_dc_lost_the_key() {
        let mut client = Client::offline();
        client.set_options(Options::new().retry(Retry::new(NoRetries)));
        let lost = losing_its_key(Error::Transport(404), || {});
        client.0.transfers.insert(client.dc(4).unwrap(), &lost);
        // An offline client opens no connection, so a second try would fail with `Disconnected`.
        let answer = client.invoke_in_dc(4, &functions::Ping { ping_id: 1 }).await;
        assert!(matches!(answer, Err(Error::Transport(404))), "{answer:?}");
        assert!(client.0.transfers.slots.lock().unwrap().is_empty(), "the lost key is still in the pool");
    }

    #[test]
    fn hands_out_each_part_once() {
        let next = AtomicI32::new(0);
        let taken: Vec<_> = std::iter::from_fn(|| take(&next, 3)).collect();
        assert_eq!(taken, [0, 1, 2]);
        assert_eq!(take(&next, 3), None);
    }

    #[tokio::test]
    async fn joins_in_order_and_stops_at_the_first_error() {
        let next = AtomicI32::new(0);
        let worker = |id: i32| {
            let next = &next;
            async move {
                let mut mine = Vec::new();
                while let Some(part) = take(next, 10) {
                    mine.push(part);
                    tokio::task::yield_now().await;
                }
                Result::Ok((id, mine))
            }
        };
        let done = try_join_all((0..3).map(worker)).await.unwrap();
        assert_eq!(done.iter().map(|d| d.0).collect::<Vec<_>>(), [0, 1, 2]);
        let mut parts: Vec<_> = done.into_iter().flat_map(|d| d.1).collect();
        parts.sort();
        assert_eq!(parts, (0..10).collect::<Vec<_>>());

        let failing = [Err(Error::Timeout), Ok(1)].map(|r| async move { r });
        assert!(matches!(try_join_all(failing.into_iter()).await, Err(Error::Timeout)));
    }

    #[tokio::test]
    async fn a_local_pool_serves_home_from_the_home_session_and_dials_nothing() {
        let client = Client::offline();
        let events = client.0.events.record();
        // Nothing listens on these ports: a dial would fail with an I/O error, not the pool's own refusal.
        let dc = |id| Dc { id, addr: ([127, 0, 0, 1], 1).into(), test: false, media: false };
        let pool = TransferPool::default();
        pool.keep_local(false);
        let home = crate::session::Session::offline();
        let (options, shared) = (&client.0.options, &client.0.events);

        let lease = pool.lease(dc(2), 8, Auth::Home(&home, 1), options, shared).await.unwrap();
        assert_eq!(lease.sessions.len(), 1, "the home session, and no connection opened for the other 7");
        let refused = pool.lease(dc(4), 1, Auth::Home(&home, 1), options, shared).await.err().unwrap();
        let refused = refused.downcast_ref::<crate::test::TestError>().cloned();
        assert_eq!(refused, Some(crate::test::TestError::NoConnection { dc_id: 4 }));
        assert_eq!(events.try_iter().filter(|e| matches!(e, ClientEvent::ConnectFailed { .. })).count(), 0);

        // An offline client's pool refuses as its requests fail.
        let away = client.0.transfers.lease(dc(4), 1, Auth::Home(&home, 1), options, shared).await;
        assert!(matches!(away, Err(Error::Disconnected)));
        assert_eq!(client.0.transfers.refusal(4).map(|e| e.to_string()), Some(Error::Disconnected.to_string()));
    }
}
