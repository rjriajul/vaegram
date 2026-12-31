use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, mpsc as std_mpsc};
use std::time::Duration;

use tokio::sync::{Notify, mpsc, oneshot};

use super::{PeerRecord, SessionData, Storage, StoredState, UpdateState};
use crate::enums::ClientEvent;
use crate::session::{Events, Salt};

const FLUSH_EVERY: Duration = Duration::from_secs(5);
const FLUSH_AT: usize = 512;
const DROP_WAIT: Duration = Duration::from_secs(10);
/// The newest peers loaded into memory at startup; older ones come from the engine when asked for.
pub(crate) const WARM_PEERS: usize = 4096;
/// The most peers that wait while the engine fails: when one more joins, the eighth changed longest ago goes.
const MAX_QUEUED: usize = 100_000;
/// Peers one flush tries in vain to read before it takes the engine for down and leaves the rest for the next flush.
const MAX_UNREAD: usize = 4;

type Job = Box<dyn FnOnce(Arc<dyn Storage>) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

enum Message {
    Run(Job),
    Flush(std_mpsc::Sender<()>),
    Finish(std_mpsc::Sender<()>),
}

/// Writes waiting for the next flush: peers coalesced by id, the newest state, and a salt to save under the
/// state already saved when there is no state to queue.
#[derive(Default)]
struct Queued {
    peers: HashMap<i64, PeerRecord>,
    // The ones among `peers` of which only the access hash is known: the flush gives them the names the engine has.
    bare: HashSet<i64>,
    state: Option<StoredState>,
    salt: Option<(i64, Salt)>,
    // Set by log_out: nothing queued or still to come may write the old account back.
    dead: bool,
    // The engine refused the last batch of peers: a full queue waits for the timer instead of asking for a flush with
    // every peer that joins it.
    failing: bool,
    // The engine refused a batch and hasn't stored all of it since.
    unwritten: bool,
    // Peers dropped past `MAX_QUEUED` since the last report. The next flush reports them: whoever queues peers may hold
    // the peer cache's lock, and the listener may want it.
    dropped: usize,
}

impl Queued {
    /// The newest queued peer `found` picks, as the engine would pick among its own.
    fn newest(&self, found: impl Fn(&PeerRecord) -> bool) -> Option<PeerRecord> {
        self.peers.values().filter(|p| found(p)).max_by_key(|p| (p.updated, p.id)).cloned()
    }

    /// Past `limit`, drops the peers changed longest ago down to seven eighths of it, and returns their ids.
    fn trim(&mut self, limit: usize) -> Vec<i64> {
        if self.peers.len() <= limit {
            return Vec::new();
        }
        let excess = self.peers.len() - (limit - limit / 8);
        let mut ages: Vec<(i64, i64)> = self.peers.values().map(|p| (p.updated, p.id)).collect();
        ages.select_nth_unstable(excess - 1);
        ages.truncate(excess);
        for (_, id) in &ages {
            self.peers.remove(id);
            self.bare.remove(id);
        }
        self.dropped += excess;
        ages.into_iter().map(|(_, id)| id).collect()
    }
}

#[derive(Default)]
struct Pending {
    queued: Mutex<Queued>,
    full: Notify,
}

impl Pending {
    fn lock(&self) -> MutexGuard<'_, Queued> {
        self.queued.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A client's storage engine, run on a thread of its own with its own runtime, so engines may block or await as
/// they like, the caller's runtime is never blocked on, and dropping the client can still save on any runtime.
pub(crate) struct Store {
    engine: Arc<dyn Storage>,
    pending: Arc<Pending>,
    // Where the thread reports what it can't write; the engine's failures never stop the client.
    events: Arc<Events>,
    worker: OnceLock<io::Result<mpsc::UnboundedSender<Message>>>,
    // Set by the first `finish`; the engine is closed for good after it.
    finished: AtomicBool,
}

impl Store {
    pub(crate) fn new(engine: Arc<dyn Storage>, events: Arc<Events>) -> Store {
        Store { engine, pending: Arc::default(), events, worker: OnceLock::new(), finished: AtomicBool::new(false) }
    }

    fn worker(&self) -> io::Result<&mpsc::UnboundedSender<Message>> {
        // Also when `finish` came before the thread ever started: a closed store never starts one.
        if self.finished.load(Ordering::Acquire) {
            return Err(stopped());
        }
        self.start()
    }

    /// Starts the store thread if it isn't running yet, finished or not.
    fn start(&self) -> io::Result<&mpsc::UnboundedSender<Message>> {
        let worker = self.worker.get_or_init(|| {
            let (tx, rx) = mpsc::unbounded_channel();
            let (engine, pending, events) = (self.engine.clone(), self.pending.clone(), self.events.clone());
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
            std::thread::Builder::new()
                .name("vaegram-store".into())
                .spawn(move || runtime.block_on(work(engine, pending, events, rx)))?;
            Ok(tx)
        });
        worker.as_ref().map_err(|e| io::Error::new(e.kind(), format!("couldn't start the store thread: {e}")))
    }

    fn started(&self) -> bool {
        self.worker.get().is_some()
    }

    #[cfg(test)]
    pub(crate) fn pending_is_empty(&self) -> bool {
        let queued = self.pending.lock();
        queued.peers.is_empty() && queued.state.is_none() && queued.salt.is_none()
    }

    /// Runs `f` on the store thread and returns what it gives.
    pub(crate) async fn call<T, F>(&self, f: impl FnOnce(Arc<dyn Storage>) -> F + Send + 'static) -> io::Result<T>
    where
        T: Send + 'static,
        F: Future<Output = io::Result<T>> + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let job: Job = Box::new(move |engine: Arc<dyn Storage>| -> Pin<Box<dyn Future<Output = ()> + Send>> {
            Box::pin(async move {
                let _ = tx.send(f(engine).await);
            })
        });
        self.worker()?.send(Message::Run(job)).map_err(|_| stopped())?;
        rx.await.map_err(|_| io::Error::other("the storage engine call didn't finish"))?
    }

    pub(crate) async fn open(&self) -> io::Result<()> {
        // Before it opens, so what the engine finds while opening is reported too.
        let events = self.events.clone();
        self.engine
            .set_reporter(Arc::new(move |error| events.warn(ClientEvent::StorageFailed { error: Arc::new(error) })));
        self.call(|e| async move { e.open().await }).await
    }

    pub(crate) async fn load_session(&self) -> io::Result<Option<SessionData>> {
        self.call(|e| async move { e.load_session().await }).await
    }

    /// The update state and salt saved for `user_id`. Another account's state, and every peer it saved, is
    /// dropped.
    pub(crate) async fn load_state(&self, user_id: i64) -> io::Result<(Option<UpdateState>, Salt)> {
        self.call(move |e| async move {
            match e.load_state().await? {
                Some(s) if s.owner == user_id => Ok((s.update, s.salt)),
                Some(_) => {
                    e.clear_peers().await?;
                    Ok(Default::default())
                }
                None => Ok(Default::default()),
            }
        })
        .await
    }

    pub(crate) async fn warm(&self) -> io::Result<Vec<PeerRecord>> {
        self.call(|e| async move { e.export_peers(Some(WARM_PEERS)).await }).await
    }

    // Each lookup checks the peers queued for the next flush first: the peer cache can let go of one the engine
    // doesn't have yet. It checks them again on the store thread once the engine has answered, since a flush that was
    // under way may have failed and put its peers back.
    pub(crate) async fn get_peer(&self, id: i64) -> io::Result<Option<PeerRecord>> {
        if let Some(queued) = self.pending.lock().peers.get(&id) {
            return Ok(Some(queued.clone()));
        }
        let pending = self.pending.clone();
        self.call(move |e| async move {
            let stored = e.get_peer_by_id(id).await?;
            Ok(pending.lock().peers.get(&id).cloned().or(stored))
        })
        .await
    }

    pub(crate) async fn get_peer_by_username(&self, username: String) -> io::Result<Option<PeerRecord>> {
        let name = username.clone();
        self.find(
            move |p| p.usernames.iter().any(|u| u.eq_ignore_ascii_case(&name)),
            move |e| async move { e.get_peer_by_username(&username).await },
        )
        .await
    }

    pub(crate) async fn get_peer_by_phone_number(&self, phone_number: String) -> io::Result<Option<PeerRecord>> {
        let number = phone_number.clone();
        self.find(
            move |p| p.phone_number.as_ref() == Some(&number),
            move |e| async move { e.get_peer_by_phone_number(&phone_number).await },
        )
        .await
    }

    /// The peer that `holds` a name or number, from the queue or else from what `ask` gets from the engine. A peer
    /// the engine still finds by a name it has since let go of isn't given: messages for the name's new owner would
    /// go to it.
    async fn find<F>(
        &self,
        holds: impl Fn(&PeerRecord) -> bool + Send + 'static,
        ask: impl FnOnce(Arc<dyn Storage>) -> F + Send + 'static,
    ) -> io::Result<Option<PeerRecord>>
    where
        F: Future<Output = io::Result<Option<PeerRecord>>> + Send + 'static,
    {
        if let Some(queued) = self.pending.lock().newest(&holds) {
            return Ok(Some(queued));
        }
        let pending = self.pending.clone();
        self.call(move |e| async move {
            let stored = ask(e).await?;
            let queued = pending.lock();
            let stored = stored.and_then(|p| match queued.peers.get(&p.id) {
                None => Some(p),
                Some(newer) if queued.bare.contains(&p.id) => Some(PeerRecord { access_hash: newer.access_hash, ..p }),
                Some(_) => None,
            });
            Ok(queued.newest(holds).or(stored))
        })
        .await
    }

    pub(crate) async fn save_session(&self, session: SessionData) -> io::Result<()> {
        let pending = self.pending.clone();
        self.call(move |e| async move {
            // Checked on the store thread, after every job queued before log_out ran.
            if pending.lock().dead {
                return Ok(());
            }
            e.save_session(&session).await
        })
        .await
    }

    /// Queues peers for the next flush; a peer queued twice is written once, as last queued. Returns the ids of the
    /// peers dropped to make room, which nothing will write unless they are queued again.
    pub(crate) fn queue_peers(&self, peers: impl IntoIterator<Item = PeerRecord>) -> Vec<i64> {
        self.queue(|queued| {
            for p in peers {
                if !queued.bare.is_empty() {
                    queued.bare.remove(&p.id);
                }
                queued.peers.insert(p.id, p);
            }
        })
    }

    /// [`queue_peers`](Self::queue_peers) for a peer of which only the access hash is known: the names queued for it
    /// or saved by the engine stay.
    pub(crate) fn queue_hash(&self, record: PeerRecord) -> Vec<i64> {
        self.queue(|queued| match queued.peers.entry(record.id) {
            Entry::Occupied(mut known) => known.get_mut().access_hash = record.access_hash,
            Entry::Vacant(free) => {
                queued.bare.insert(record.id);
                free.insert(record);
            }
        })
    }

    fn queue(&self, add: impl FnOnce(&mut Queued)) -> Vec<i64> {
        let (full, dropped) = {
            let mut queued = self.pending.lock();
            if queued.dead {
                return Vec::new();
            }
            add(&mut queued);
            let dropped = queued.trim(MAX_QUEUED);
            (queued.peers.len() >= FLUSH_AT && !queued.failing, dropped)
        };
        self.start_flushing();
        if full {
            self.pending.full.notify_one();
        }
        dropped
    }

    pub(crate) fn queue_state(&self, state: StoredState) {
        {
            let mut queued = self.pending.lock();
            if queued.dead {
                return;
            }
            queued.salt = None;
            queued.state = Some(state);
        }
        self.start_flushing();
    }

    /// Queues `owner`'s salt alone, keeping the update state saved for them.
    pub(crate) fn queue_salt(&self, owner: i64, salt: Salt) {
        {
            let mut queued = self.pending.lock();
            if queued.dead {
                return;
            }
            match &mut queued.state {
                Some(state) if state.owner == owner => state.salt = salt,
                _ => queued.salt = Some((owner, salt)),
            }
        }
        self.start_flushing();
    }

    fn start_flushing(&self) {
        // A finished store writes nothing more; what is queued after it stays in memory.
        if self.finished.load(Ordering::Acquire) {
            return;
        }
        if let Err(e) = self.worker() {
            self.events.storage_failed(e.kind(), format_args!("{e}; saves wait until it starts"));
        }
    }

    /// Returns once everything queued so far is written, or has failed and been queued again. An engine that takes
    /// longer than `DROP_WAIT` is reported and left to it, so one that never answers can't keep `run` from returning.
    pub(crate) async fn flush(&self) {
        if !self.started() {
            return;
        }
        let (tx, rx) = std_mpsc::channel();
        if self.worker().and_then(|w| w.send(Message::Flush(tx)).map_err(|_| stopped())).is_err() {
            return;
        }
        // On the blocking pool, as in `close`: the engine takes real time, also where a test paused tokio's clock.
        let waited = tokio::task::spawn_blocking(move || rx.recv_timeout(DROP_WAIT)).await;
        if matches!(waited, Ok(Err(std_mpsc::RecvTimeoutError::Timeout))) {
            self.events.storage_failed(
                io::ErrorKind::TimedOut,
                format_args!("the storage engine is still saving after {DROP_WAIT:?}; not waiting for it"),
            );
        }
    }

    /// Forgets the session, the state and every peer, and stops any write queued or still to come.
    pub(crate) async fn delete(&self) -> io::Result<()> {
        {
            let mut queued = self.pending.lock();
            queued.dead = true;
            queued.peers.clear();
            queued.bare.clear();
            queued.state = None;
            queued.salt = None;
        }
        self.call(|e| async move { e.delete().await }).await
    }

    /// Queues `state`, writes what is queued and closes the engine, blocking this thread on it for at most
    /// `DROP_WAIT`. Called by `disconnect`, and as `run` returns after it, from whatever thread does it.
    pub(crate) fn finish(&self, state: Option<StoredState>) {
        if let Some(done) = self.send_finish(state) {
            wait(&self.events, &done);
        }
    }

    /// [`finish`](Self::finish) for a dropped client. On a runtime's thread the wait goes to that runtime's blocking
    /// pool, so no thread that runs tasks is held up, a `current_thread` runtime's only one included; the runtime
    /// still waits for it when it shuts down, so returning from `main` doesn't cut the last save short. Off a
    /// runtime, it waits here.
    pub(crate) fn finish_in_background(&self, state: Option<StoredState>) {
        let Some(done) = self.send_finish(state) else { return };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                let events = self.events.clone();
                drop(runtime.spawn_blocking(move || wait(&events, &done)));
            }
            Err(_) => wait(&self.events, &done),
        }
    }

    /// [`finish`](Self::finish), awaited: the task waits, for at most `DROP_WAIT`, and its thread goes on running
    /// others.
    pub(crate) async fn close(&self, state: Option<StoredState>) {
        let Some(done) = self.send_finish(state) else { return };
        let events = self.events.clone();
        let _ = tokio::task::spawn_blocking(move || wait(&events, &done)).await;
    }

    /// Queues `state` and has the store thread write what is queued and close the engine; what it hands back hears
    /// when that's done. Only the first call of `finish`, `finish_in_background` or `close` does anything: the store
    /// thread ends with it, so later calls to the engine fail and later writes are dropped. `None` when there is
    /// nothing to wait for.
    fn send_finish(&self, state: Option<StoredState>) -> Option<std_mpsc::Receiver<()>> {
        if self.finished.swap(true, Ordering::AcqRel) {
            return None;
        }
        let worker = match state {
            Some(state) => {
                self.queue_state(state);
                // The last state is saved even when nothing started the thread before.
                match self.start() {
                    Ok(worker) => worker,
                    Err(e) => {
                        self.events.storage_failed(e.kind(), format_args!("{e}; the last update state isn't saved"));
                        return None;
                    }
                }
            }
            None => match self.worker.get() {
                Some(Ok(worker)) => worker,
                _ => return None,
            },
        };
        let (tx, rx) = std_mpsc::channel();
        worker.send(Message::Finish(tx)).ok()?;
        Some(rx)
    }
}

/// Blocks this thread until the store thread has finished, for at most `DROP_WAIT`.
fn wait(events: &Events, done: &std_mpsc::Receiver<()>) {
    if done.recv_timeout(DROP_WAIT).is_err() {
        events.storage_failed(
            io::ErrorKind::TimedOut,
            format_args!("the storage engine didn't finish saving within {DROP_WAIT:?}; giving up on it"),
        );
    }
}

fn stopped() -> io::Error {
    io::Error::other("the store thread stopped")
}

async fn work(
    engine: Arc<dyn Storage>,
    pending: Arc<Pending>,
    events: Arc<Events>,
    mut rx: mpsc::UnboundedReceiver<Message>,
) {
    let mut tick = tokio::time::interval(FLUSH_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await;
    let save = || isolated(&events, flush(engine.clone(), pending.clone(), events.clone()), "while saving");
    loop {
        tokio::select! {
            message = rx.recv() => match message {
                Some(Message::Run(job)) => isolated(&events, job(engine.clone()), "in a call").await,
                Some(Message::Flush(done)) => {
                    save().await;
                    let _ = done.send(());
                }
                Some(Message::Finish(done)) => {
                    save().await;
                    isolated(&events, close(engine.clone(), events.clone()), "while closing").await;
                    let _ = done.send(());
                    return;
                }
                None => {
                    save().await;
                    return isolated(&events, close(engine.clone(), events.clone()), "while closing").await;
                }
            },
            _ = tick.tick() => save().await,
            _ = pending.full.notified() => save().await,
        }
    }
}

/// Runs `task` as a task of its own, so an engine that panics fails that one job, not the store thread.
async fn isolated(events: &Events, task: impl Future<Output = ()> + Send + 'static, what: &str) {
    if let Err(e) = tokio::spawn(task).await {
        let why = format!("the storage engine panicked {what}: {e}; the store keeps going");
        events.storage_failed(io::ErrorKind::Other, why);
    }
}

async fn close(engine: Arc<dyn Storage>, events: Arc<Events>) {
    if let Err(e) = engine.close().await {
        events.storage_failed(e.kind(), format_args!("failed to close the storage engine: {e}"));
    }
}

/// The state goes first: it is one small write, and a slow engine may not get through the peers before the process
/// ends.
async fn flush(engine: Arc<dyn Storage>, pending: Arc<Pending>, events: Arc<Events>) {
    let state = pending.lock().state.take();
    if let Some(state) = state.filter(|_| !pending.lock().dead) {
        if let Err(e) = engine.save_state(&state).await {
            events.storage_failed(e.kind(), format_args!("failed to save the update state: {e}"));
            pending.lock().state.get_or_insert(state);
        }
    }
    let salt = pending.lock().salt.take();
    if let Some((owner, salt)) = salt.filter(|_| !pending.lock().dead) {
        if let Err(e) = save_salt(&*engine, owner, salt).await {
            events.storage_failed(e.kind(), format_args!("failed to save the server salt: {e}"));
            let mut queued = pending.lock();
            if queued.state.is_none() {
                queued.salt.get_or_insert((owner, salt));
            }
        }
    }
    let (mut peers, bare, failed) = {
        let mut queued = pending.lock();
        (std::mem::take(&mut queued.peers), std::mem::take(&mut queued.bare), queued.unwritten)
    };
    if !peers.is_empty() && !pending.lock().dead {
        let (unread, why) = keep_names(&*engine, &mut peers, &bare, failed).await;
        if let Some(e) = why {
            let kept = unread.len();
            events.storage_failed(e.kind(), format_args!("failed to read {kept} known chats, saving them later: {e}"));
        }
        let peers: Vec<PeerRecord> = peers.into_values().collect();
        let written = if peers.is_empty() { Ok(()) } else { engine.update_peers(&peers).await };
        if let Err(e) = &written {
            events.storage_failed(e.kind(), format_args!("failed to save {} known chats: {e}", peers.len()));
        }
        let dropped = {
            let mut queued = pending.lock();
            let queued = &mut *queued;
            queued.failing = written.is_err() || !unread.is_empty();
            queued.unwritten = written.is_err() || (queued.unwritten && !unread.is_empty());
            // Back in the queue, unless a newer record of the same peer arrived meanwhile; a newer hash alone joins
            // the names. The next peer queued trims it, so that whoever queues hears which ones went.
            let unwritten = if written.is_err() { peers } else { Vec::new() };
            for p in unwritten.into_iter().chain(unread) {
                let (id, unnamed) = (p.id, bare.contains(&p.id));
                match queued.peers.entry(id) {
                    Entry::Vacant(free) => {
                        free.insert(p);
                        if unnamed {
                            queued.bare.insert(id);
                        }
                    }
                    Entry::Occupied(mut newer) => {
                        if !unnamed && queued.bare.remove(&id) {
                            let access_hash = newer.get().access_hash;
                            newer.insert(PeerRecord { access_hash, ..p });
                        }
                    }
                }
            }
            std::mem::take(&mut queued.dropped)
        };
        if dropped > 0 {
            events.storage_failed(
                io::ErrorKind::Other,
                format_args!("the storage engine can't keep up; {dropped} known chats were dropped unsaved"),
            );
        }
    }
}

/// Gives the `bare` ones among `peers` the names, and their time, the engine has for them, and leaves out those whose
/// hash it has already, unless a write `failed` before: an engine may hold in memory what it couldn't store. A damaged
/// record has no names to keep, so it is written over. Those the engine can't read for another reason are taken out
/// and returned with the last error, so they hold no other peer back.
async fn keep_names(
    engine: &dyn Storage,
    peers: &mut HashMap<i64, PeerRecord>,
    bare: &HashSet<i64>,
    failed: bool,
) -> (Vec<PeerRecord>, Option<io::Error>) {
    let (mut unread, mut why) = (Vec::new(), None);
    // Each read of an engine that doesn't answer would take its whole timeout.
    let gone = |e: &io::Error| matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::ConnectionAborted);
    for &id in bare {
        if unread.len() < MAX_UNREAD && !why.as_ref().is_some_and(gone) {
            match engine.get_peer_by_id(id).await {
                Ok(Some(stored)) => {
                    let Some(peer) = peers.get_mut(&id) else { continue };
                    if peer.access_hash == stored.access_hash && !failed {
                        peers.remove(&id);
                    } else {
                        *peer = PeerRecord { access_hash: peer.access_hash, ..stored };
                    }
                    continue;
                }
                Ok(None) => continue,
                Err(e) if e.kind() == io::ErrorKind::InvalidData => continue,
                Err(e) => why = Some(e),
            }
        }
        unread.extend(peers.remove(&id));
    }
    (unread, why)
}

async fn save_salt(engine: &dyn Storage, owner: i64, salt: Salt) -> io::Result<()> {
    let update = engine.load_state().await?.filter(|s| s.owner == owner).and_then(|s| s.update);
    engine.save_state(&StoredState::new(owner, salt, update)).await
}

/// An engine over memory that records every call and can be told to fail them all.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Recording {
    calls: Mutex<Vec<&'static str>>,
    inner: super::MemoryStorage,
    fail: bool,
    // The one peer that can't be read.
    unreadable: Option<i64>,
    // Reads that go unanswered.
    silent: bool,
    // The next `update_peers` keeps the peers in memory and then fails, as an engine that uploads a copy may.
    upload_fails: std::sync::atomic::AtomicBool,
    // Reports "the engine warns" when it opens, as an engine that finds something wrong with its data would.
    warns: bool,
    reports: super::Reports,
}

#[cfg(test)]
impl Recording {
    pub(crate) fn failing() -> Recording {
        Recording { fail: true, ..Recording::default() }
    }

    pub(crate) fn warning() -> Recording {
        Recording { warns: true, ..Recording::default() }
    }

    pub(crate) fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().clone()
    }

    fn call(&self, name: &'static str) -> io::Result<()> {
        self.calls.lock().unwrap().push(name);
        if self.fail { Err(io::Error::other("store is down")) } else { Ok(()) }
    }
}

#[cfg(test)]
impl Storage for Recording {
    fn set_reporter(&self, reporter: super::StorageReporter) {
        self.reports.set(reporter);
    }

    fn open(&self) -> super::StorageFuture<'_, ()> {
        Box::pin(async move {
            if self.warns {
                self.reports.report(io::Error::other("the engine warns"));
            }
            self.call("open")
        })
    }

    fn close(&self) -> super::StorageFuture<'_, ()> {
        Box::pin(async move { self.call("close") })
    }

    fn delete(&self) -> super::StorageFuture<'_, ()> {
        Box::pin(async move {
            self.call("delete")?;
            self.inner.delete().await
        })
    }

    fn load_session(&self) -> super::StorageFuture<'_, Option<SessionData>> {
        Box::pin(async move {
            self.call("load_session")?;
            self.inner.load_session().await
        })
    }

    fn save_session<'a>(&'a self, session: &'a SessionData) -> super::StorageFuture<'a, ()> {
        Box::pin(async move {
            self.call("save_session")?;
            self.inner.save_session(session).await
        })
    }

    fn load_state(&self) -> super::StorageFuture<'_, Option<StoredState>> {
        Box::pin(async move {
            self.call("load_state")?;
            self.inner.load_state().await
        })
    }

    fn save_state<'a>(&'a self, state: &'a StoredState) -> super::StorageFuture<'a, ()> {
        Box::pin(async move {
            self.call("save_state")?;
            self.inner.save_state(state).await
        })
    }

    fn update_peers<'a>(&'a self, peers: &'a [PeerRecord]) -> super::StorageFuture<'a, ()> {
        Box::pin(async move {
            self.call("update_peers")?;
            self.inner.update_peers(peers).await?;
            let fails = self.upload_fails.swap(false, std::sync::atomic::Ordering::Relaxed);
            if fails { Err(io::Error::other("the upload failed")) } else { Ok(()) }
        })
    }

    fn get_peer_by_username<'a>(&'a self, username: &'a str) -> super::StorageFuture<'a, Option<PeerRecord>> {
        Box::pin(async move {
            self.call("get_peer_by_username")?;
            self.inner.get_peer_by_username(username).await
        })
    }

    fn get_peer_by_phone_number<'a>(&'a self, phone_number: &'a str) -> super::StorageFuture<'a, Option<PeerRecord>> {
        Box::pin(async move {
            self.call("get_peer_by_phone_number")?;
            self.inner.get_peer_by_phone_number(phone_number).await
        })
    }

    fn get_peer_by_id(&self, id: i64) -> super::StorageFuture<'_, Option<PeerRecord>> {
        Box::pin(async move {
            self.call("get_peer_by_id")?;
            if self.unreadable == Some(id) {
                return Err(io::Error::other("can't read it"));
            }
            if self.silent {
                return Err(io::ErrorKind::TimedOut.into());
            }
            self.inner.get_peer_by_id(id).await
        })
    }

    fn export_peers(&self, limit: Option<usize>) -> super::StorageFuture<'_, Vec<PeerRecord>> {
        Box::pin(async move {
            self.call("export_peers")?;
            self.inner.export_peers(limit).await
        })
    }

    fn clear_peers(&self) -> super::StorageFuture<'_, ()> {
        Box::pin(async move {
            self.call("clear_peers")?;
            self.inner.clear_peers().await
        })
    }
}

/// An engine over memory whose state saves wait for [`let_through`](Gated::let_through), as a slow remote engine's
/// would.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Gated {
    inner: super::MemoryStorage,
    gate: Notify,
}

#[cfg(test)]
impl Gated {
    /// Lets one state save through, the one waiting or the next to come.
    pub(crate) fn let_through(&self) {
        self.gate.notify_one();
    }
}

#[cfg(test)]
impl Storage for Gated {
    fn delete(&self) -> super::StorageFuture<'_, ()> {
        self.inner.delete()
    }

    fn load_session(&self) -> super::StorageFuture<'_, Option<SessionData>> {
        self.inner.load_session()
    }

    fn save_session<'a>(&'a self, session: &'a SessionData) -> super::StorageFuture<'a, ()> {
        self.inner.save_session(session)
    }

    fn load_state(&self) -> super::StorageFuture<'_, Option<StoredState>> {
        self.inner.load_state()
    }

    fn save_state<'a>(&'a self, state: &'a StoredState) -> super::StorageFuture<'a, ()> {
        Box::pin(async move {
            self.gate.notified().await;
            self.inner.save_state(state).await
        })
    }

    fn update_peers<'a>(&'a self, peers: &'a [PeerRecord]) -> super::StorageFuture<'a, ()> {
        self.inner.update_peers(peers)
    }

    fn get_peer_by_id(&self, id: i64) -> super::StorageFuture<'_, Option<PeerRecord>> {
        self.inner.get_peer_by_id(id)
    }

    fn export_peers(&self, limit: Option<usize>) -> super::StorageFuture<'_, Vec<PeerRecord>> {
        self.inner.export_peers(limit)
    }

    fn clear_peers(&self) -> super::StorageFuture<'_, ()> {
        self.inner.clear_peers()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::{Gated, Recording, Store};
    use crate::enums::ClientEvent;
    use crate::session::{Events, Salt};
    use crate::storage::{MemoryStorage, PeerRecord, Storage, StorageFuture, StoredState, UpdateState};

    fn state(pts: i32) -> StoredState {
        StoredState::new(7, Salt::default(), Some(UpdateState { pts, date: 1, ..UpdateState::default() }))
    }

    #[tokio::test]
    async fn jobs_run_on_the_store_thread() {
        let store = Store::new(Arc::new(MemoryStorage::new()), Arc::default());
        let name = store.call(|_| async { Ok(std::thread::current().name().map(str::to_owned)) }).await.unwrap();
        assert_eq!(name.as_deref(), Some("vaegram-store"));
        assert_ne!(std::thread::current().name(), Some("vaegram-store"));
    }

    #[tokio::test]
    async fn peers_are_coalesced_by_id() {
        let engine = Arc::new(Recording::default());
        let store = Store::new(engine.clone(), Arc::default());
        let mut newer = PeerRecord::new(1, 2);
        newer.updated = 5;
        store.queue_peers([PeerRecord::new(1, 1), PeerRecord::new(2, 1)]);
        store.queue_peers([newer.clone()]);
        store.flush().await;
        assert_eq!(engine.calls(), ["update_peers"], "one write for the batch");
        let saved = engine.export_peers(None).await.unwrap();
        assert_eq!(saved, [newer, PeerRecord::new(2, 1)]);
    }

    // Hundreds of peers can take a remote engine longer than the process has left as it stops.
    #[tokio::test]
    async fn the_state_is_written_before_the_peers() {
        let engine = Arc::new(Recording::default());
        let store = Store::new(engine.clone(), Arc::default());
        // Both queued before the store thread starts, so one flush writes them.
        store.pending.lock().peers.insert(1, PeerRecord::new(1, 1));
        store.queue_state(state(3));
        store.flush().await;
        assert_eq!(engine.calls(), ["save_state", "update_peers"]);
    }

    #[tokio::test]
    async fn a_failed_flush_keeps_the_writes_queued() {
        let store = Store::new(Arc::new(Recording::failing()), Arc::default());
        store.queue_peers([PeerRecord::new(1, 1)]);
        store.queue_state(state(3));
        store.flush().await;
        let queued = store.pending.lock();
        assert_eq!(
            (queued.peers.len(), queued.state.as_ref().and_then(|s| s.update.as_ref()).map(|u| u.pts)),
            (1, Some(3))
        );
    }

    #[tokio::test]
    async fn a_peer_the_engine_cannot_read_waits_alone() {
        let engine = Arc::new(Recording { unreadable: Some(1), ..Recording::default() });
        let store = Store::new(engine.clone(), Arc::default());
        store.queue_hash(PeerRecord::new(1, 5));
        store.queue_peers([PeerRecord::new(2, 6)]);
        store.flush().await;
        assert_eq!(engine.export_peers(None).await.unwrap(), [PeerRecord::new(2, 6)]);
        let queued = store.pending.lock();
        assert_eq!(queued.peers.keys().collect::<Vec<_>>(), [&1]);
        assert!(queued.bare.contains(&1), "its next flush would write over the names");
    }

    #[tokio::test]
    async fn a_hash_the_engine_failed_to_store_is_written_again() {
        let engine = Arc::new(Recording { upload_fails: true.into(), ..Recording::default() });
        let store = Store::new(engine.clone(), Arc::default());
        store.queue_hash(PeerRecord::new(1, 5));
        store.flush().await;
        store.flush().await;
        let writes = || engine.calls().iter().filter(|&&call| call == "update_peers").count();
        assert_eq!((writes(), store.pending.lock().peers.len()), (2, 0));
        // Stored now, so the same hash needs no write.
        store.queue_hash(PeerRecord::new(1, 5));
        store.flush().await;
        assert_eq!(writes(), 2);
    }

    #[tokio::test]
    async fn an_engine_that_does_not_answer_is_asked_once_a_flush() {
        let engine = Arc::new(Recording { silent: true, ..Recording::default() });
        let store = Store::new(engine.clone(), Arc::default());
        for id in 1..=3 {
            store.queue_hash(PeerRecord::new(id, 5));
        }
        store.flush().await;
        assert_eq!(engine.calls(), ["get_peer_by_id"]);
        assert_eq!(store.pending.lock().peers.len(), 3);
    }

    /// Counted on the store thread, between two saves: a full queue asks for another one, which has the peers out
    /// until the engine refuses them.
    async fn queued_peers(store: &Store) -> usize {
        let pending = store.pending.clone();
        store.call(move |_| async move { Ok(pending.lock().peers.len()) }).await.unwrap()
    }

    // A full disk on a busy bot: every new peer used to start another write of the whole queue and report it.
    #[tokio::test]
    async fn a_full_queue_waits_for_the_timer_while_the_engine_fails() {
        let engine = Arc::new(Recording::failing());
        let events = Arc::new(Events::default());
        let _got = events.record();
        let store = Store::new(engine.clone(), events);
        let known = super::FLUSH_AT as i64 + 1;
        store.queue_peers((1..known).map(|id| PeerRecord::new(id, 1)));
        store.flush().await;
        let before = engine.calls().len();
        for id in known..known + 30 {
            store.queue_peers([PeerRecord::new(id, 1)]);
            // A turn of the store thread, in which it takes up a flush it was asked for.
            store.call(|_| async { Ok(()) }).await.unwrap();
        }
        // One more at most: the flush the full queue asked for before the engine first failed.
        let more = engine.calls().len() - before;
        assert!(more <= 1, "{more} more attempts for 30 peers");
        assert_eq!(queued_peers(&store).await, super::FLUSH_AT + 30, "a peer was lost");
    }

    #[tokio::test]
    async fn peers_waiting_for_a_failing_engine_are_capped() {
        let events = Arc::new(Events::default());
        let got = events.record();
        let store = Store::new(Arc::new(Recording::failing()), events);
        let changed = |id: i64| PeerRecord { updated: id, ..PeerRecord::new(id, 1) };
        // Put there directly: the store thread isn't started yet, so no flush has them out as the last one joins.
        store.pending.lock().peers.extend((1..=super::MAX_QUEUED as i64).map(|id| (id, changed(id))));
        let mut dropped = store.queue_peers([changed(super::MAX_QUEUED as i64 + 1)]);
        dropped.sort_unstable();
        assert!(dropped.into_iter().eq(1..=super::MAX_QUEUED as i64 / 8 + 1), "not the ones changed longest ago");
        store.flush().await;
        assert_eq!(queued_peers(&store).await, super::MAX_QUEUED - super::MAX_QUEUED / 8);
        let reports: Vec<String> = got.try_iter().map(|e| format!("{e:?}")).collect();
        assert!(reports.iter().any(|r| r.contains("known chats were dropped unsaved")), "{reports:?}");
    }

    // Until the next flush the engine still has the old name: "@alice" went to the user who had just let it go.
    #[tokio::test]
    async fn a_name_let_go_of_no_longer_finds_the_peer_the_engine_has_it_for() {
        let engine = Arc::new(MemoryStorage::new());
        let mut alice = PeerRecord::new(100, 5);
        (alice.usernames, alice.phone_number, alice.updated) = (vec!["alice".into()], Some("1555".into()), 10);
        engine.update_peers(&[alice.clone()]).await.unwrap();
        let store = Store::new(engine, Arc::default());
        assert_eq!(store.get_peer_by_username("alice".into()).await.unwrap(), Some(alice));
        let mut renamed = PeerRecord::new(100, 5);
        (renamed.usernames, renamed.updated) = (vec!["bob".into()], 20);
        store.pending.lock().peers.insert(100, renamed.clone());
        assert_eq!(store.get_peer_by_username("alice".into()).await.unwrap(), None);
        assert_eq!(store.get_peer_by_phone_number("1555".into()).await.unwrap(), None);
        assert_eq!(store.get_peer_by_username("bob".into()).await.unwrap(), Some(renamed));
    }

    // `run` waits for this flush as it stops: a remote engine that never answers kept it from returning.
    #[tokio::test(start_paused = true)]
    async fn a_flush_gives_up_on_an_engine_that_never_answers() {
        let events = Arc::new(Events::default());
        let got = events.record();
        let store = Store::new(Arc::new(Stuck(MemoryStorage::new())), events);
        store.queue_state(state(1));
        let flushed = tokio::time::timeout(super::DROP_WAIT * 2, store.flush()).await;
        assert!(flushed.is_ok(), "the flush still waits");
        let got: Vec<ClientEvent> = got.try_iter().collect();
        let [ClientEvent::StorageFailed { error }] = &got[..] else { panic!("{got:?}") };
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn a_failed_save_reaches_the_event_listener() {
        let events = Arc::new(Events::default());
        let got = events.record();
        let store = Store::new(Arc::new(Recording::failing()), events);
        store.queue_state(state(3));
        store.flush().await;
        let got: Vec<ClientEvent> = got.try_iter().collect();
        let [ClientEvent::StorageFailed { error }] = &got[..] else { panic!("{got:?}") };
        assert_eq!(error.to_string(), "failed to save the update state: store is down");
    }

    #[tokio::test]
    async fn what_an_engine_reports_reaches_the_event_listener() {
        let events = Arc::new(Events::default());
        let got = events.record();
        let store = Store::new(Arc::new(Recording::warning()), events);
        store.open().await.unwrap();
        let got: Vec<ClientEvent> = got.try_iter().collect();
        let [ClientEvent::StorageFailed { error }] = &got[..] else { panic!("{got:?}") };
        assert_eq!(error.to_string(), "the engine warns");
    }

    #[tokio::test]
    async fn drop_flushes_the_last_state() {
        let engine = Arc::new(MemoryStorage::new());
        let store = Store::new(engine.clone(), Arc::default());
        store.queue_peers([PeerRecord::new(1, 1)]);
        let saved = tokio::task::spawn_blocking(move || store.finish(Some(state(9)))).await;
        saved.unwrap();
        assert_eq!(engine.load_state().await.unwrap(), Some(state(9)));
        assert_eq!(engine.export_peers(None).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_store_finished_before_it_started_never_touches_the_engine() {
        let engine = Arc::new(Recording::default());
        let store = Store::new(engine.clone(), Arc::default());
        store.finish(None);
        store.queue_peers([PeerRecord::new(1, 1)]);
        let loaded = store.get_peer(2).await;
        store.flush().await;
        assert!(loaded.is_err(), "{loaded:?}");
        assert!(!store.started(), "a thread started after finish");
        assert!(engine.calls().is_empty(), "{:?}", engine.calls());
    }

    #[tokio::test]
    async fn a_store_that_never_worked_starts_no_thread_on_drop() {
        let store = Store::new(Arc::new(MemoryStorage::new()), Arc::default());
        store.finish(None);
        assert!(!store.started());
    }

    // An offline client, or one given its store with `set_store`, may never have started the thread.
    #[tokio::test]
    async fn finish_saves_the_last_state_of_a_store_that_never_started() {
        let engine = Arc::new(MemoryStorage::new());
        let store = Store::new(engine.clone(), Arc::default());
        tokio::task::spawn_blocking(move || store.finish(Some(state(9)))).await.unwrap();
        assert_eq!(engine.load_state().await.unwrap(), Some(state(9)));
    }

    /// Never finishes a state save.
    struct Stuck(MemoryStorage);

    impl Storage for Stuck {
        fn delete(&self) -> StorageFuture<'_, ()> {
            self.0.delete()
        }
        fn load_session(&self) -> StorageFuture<'_, Option<crate::storage::SessionData>> {
            self.0.load_session()
        }
        fn save_session<'a>(&'a self, s: &'a crate::storage::SessionData) -> StorageFuture<'a, ()> {
            self.0.save_session(s)
        }
        fn load_state(&self) -> StorageFuture<'_, Option<StoredState>> {
            self.0.load_state()
        }
        fn save_state<'a>(&'a self, _: &'a StoredState) -> StorageFuture<'a, ()> {
            Box::pin(std::future::pending())
        }
        fn update_peers<'a>(&'a self, p: &'a [PeerRecord]) -> StorageFuture<'a, ()> {
            self.0.update_peers(p)
        }
        fn get_peer_by_id(&self, id: i64) -> StorageFuture<'_, Option<PeerRecord>> {
            self.0.get_peer_by_id(id)
        }
        fn clear_peers(&self) -> StorageFuture<'_, ()> {
            self.0.clear_peers()
        }
    }

    #[tokio::test]
    async fn drop_gives_up_after_the_timeout() {
        let store = Store::new(Arc::new(Stuck(MemoryStorage::new())), Arc::default());
        store.queue_peers([PeerRecord::new(1, 1)]);
        let started = std::time::Instant::now();
        tokio::task::spawn_blocking(move || store.finish(Some(state(1)))).await.unwrap();
        let waited = started.elapsed();
        assert!(waited >= super::DROP_WAIT && waited < super::DROP_WAIT + Duration::from_secs(5), "{waited:?}");
    }

    // A client dropped on a `current_thread` runtime: blocking its one thread would stall every task.
    #[tokio::test]
    async fn a_drop_on_a_runtime_thread_hands_the_wait_off() {
        let engine = Arc::new(Gated::default());
        let store = Store::new(engine.clone(), Arc::default());
        let started = std::time::Instant::now();
        store.finish_in_background(Some(state(9)));
        let waited = started.elapsed();
        assert!(waited < Duration::from_secs(5), "the dropping thread waited {waited:?}");
        engine.let_through();
        let mut saved = None;
        for _ in 0..500 {
            saved = engine.load_state().await.unwrap();
            if saved.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(saved, Some(state(9)));
    }

    // Returning from `main` drops the runtime, which waits for the handed-off wait: the last save isn't cut short.
    #[test]
    fn a_runtime_shutting_down_waits_for_the_last_save() {
        let engine = Arc::new(Gated::default());
        let store = Store::new(engine.clone(), Arc::default());
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async { store.finish_in_background(Some(state(9))) });
        let gate = engine.clone();
        let late = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            gate.let_through();
        });
        drop(runtime);
        late.join().unwrap();
        let after = tokio::runtime::Builder::new_current_thread().build().unwrap();
        assert_eq!(after.block_on(engine.load_state()).unwrap(), Some(state(9)));
    }

    // On this `current_thread` runtime the task that lets the save through runs only if `close` yields.
    #[tokio::test]
    async fn close_awaits_the_last_save_without_blocking_the_thread() {
        let engine = Arc::new(Gated::default());
        let store = Store::new(engine.clone(), Arc::default());
        store.queue_peers([PeerRecord::new(1, 1)]);
        let gate = engine.clone();
        let opened = tokio::spawn(async move { gate.let_through() });
        store.close(Some(state(9))).await;
        opened.await.unwrap();
        assert_eq!(engine.load_state().await.unwrap(), Some(state(9)), "close returned before the save");
        assert_eq!(engine.export_peers(None).await.unwrap().len(), 1);
        assert!(store.get_peer(2).await.is_err(), "the store still runs after close");
    }

    #[tokio::test]
    async fn log_out_stops_queued_writes() {
        let engine = Arc::new(Recording::default());
        let store = Store::new(engine.clone(), Arc::default());
        store.queue_peers([PeerRecord::new(1, 1)]);
        store.queue_state(state(2));
        store.delete().await.unwrap();
        store.queue_peers([PeerRecord::new(2, 1)]);
        store.queue_state(state(3));
        let mut session = crate::storage::SessionData::new(2, [1; 256]);
        session.user_id = 7;
        store.save_session(session).await.unwrap();
        store.flush().await;
        assert_eq!(engine.calls(), ["delete"]);
    }

    #[tokio::test]
    async fn state_of_another_account_clears_peers() {
        let engine = Arc::new(MemoryStorage::new());
        engine.save_state(&state(4)).await.unwrap();
        engine.update_peers(&[PeerRecord::new(1, 1)]).await.unwrap();
        let store = Store::new(engine.clone(), Arc::default());
        let mine = store.load_state(7).await.unwrap();
        let other = store.load_state(8).await.unwrap();
        assert_eq!(mine.0.map(|u| u.pts), Some(4));
        assert_eq!(other, (None, Salt::default()));
        assert!(engine.export_peers(None).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_salt_alone_keeps_the_saved_update() {
        let engine = Arc::new(MemoryStorage::new());
        engine.save_state(&state(4)).await.unwrap();
        let store = Store::new(engine.clone(), Arc::default());
        let salt = Salt { value: 9, time_offset: 2 };
        store.queue_salt(7, salt);
        store.flush().await;
        assert_eq!(engine.load_state().await.unwrap(), Some(StoredState { salt, ..state(4) }));

        store.queue_salt(8, salt);
        store.flush().await;
        assert_eq!(engine.load_state().await.unwrap(), Some(StoredState::new(8, salt, None)));
        assert!(store.pending_is_empty());
    }

    #[tokio::test]
    async fn a_queued_state_takes_a_later_salt() {
        let engine = Arc::new(MemoryStorage::new());
        let store = Store::new(engine.clone(), Arc::default());
        let salt = Salt { value: 9, time_offset: 2 };
        store.queue_state(state(5));
        store.queue_salt(7, salt);
        store.flush().await;
        assert_eq!(engine.load_state().await.unwrap(), Some(StoredState { salt, ..state(5) }));
    }

    /// Panics on the first peer lookup and on the first peer write.
    #[derive(Default)]
    struct Panicky {
        inner: MemoryStorage,
        looked_up: AtomicBool,
        wrote: AtomicBool,
    }

    impl Storage for Panicky {
        fn delete(&self) -> StorageFuture<'_, ()> {
            self.inner.delete()
        }
        fn load_session(&self) -> StorageFuture<'_, Option<crate::storage::SessionData>> {
            self.inner.load_session()
        }
        fn save_session<'a>(&'a self, s: &'a crate::storage::SessionData) -> StorageFuture<'a, ()> {
            self.inner.save_session(s)
        }
        fn load_state(&self) -> StorageFuture<'_, Option<StoredState>> {
            self.inner.load_state()
        }
        fn save_state<'a>(&'a self, s: &'a StoredState) -> StorageFuture<'a, ()> {
            self.inner.save_state(s)
        }
        fn update_peers<'a>(&'a self, p: &'a [PeerRecord]) -> StorageFuture<'a, ()> {
            assert!(self.wrote.swap(true, Ordering::SeqCst), "engine bug");
            self.inner.update_peers(p)
        }
        fn get_peer_by_id(&self, id: i64) -> StorageFuture<'_, Option<PeerRecord>> {
            assert!(self.looked_up.swap(true, Ordering::SeqCst), "engine bug");
            self.inner.get_peer_by_id(id)
        }
        fn clear_peers(&self) -> StorageFuture<'_, ()> {
            self.inner.clear_peers()
        }
    }

    #[tokio::test]
    async fn a_panicking_engine_fails_one_job_and_the_store_keeps_going() {
        let engine = Arc::new(Panicky::default());
        let store = Store::new(engine.clone(), Arc::default());
        assert!(store.get_peer(1).await.is_err());
        assert_eq!(store.get_peer(1).await.unwrap(), None);

        store.queue_peers([PeerRecord::new(1, 1)]);
        store.flush().await;
        store.queue_peers([PeerRecord::new(2, 1)]);
        store.flush().await;
        assert_eq!(engine.inner.export_peers(None).await.unwrap(), [PeerRecord::new(2, 1)]);
    }
}
