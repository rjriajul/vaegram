pub(crate) mod cache;
mod difference;
mod entities;
pub(crate) mod listeners;
mod nested;
pub(crate) mod router;
mod tasks;
mod tracker;

use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use difference::Read;
pub(crate) use entities::Entities;
#[cfg(feature = "unstable-raw")]
pub(crate) use entities::remember_peers;
pub(crate) use router::{Router, Routes};
use tasks::Tasks;
pub(crate) use tasks::{panicked, report, without_slot};
use tracker::{Key, Tracker};

use crate::Client;
use crate::enums::{ClientEvent, SkipReason};
use crate::errors::{Error, Result};
use crate::raw::{base, types};
use crate::session::{Incoming, UpdatesRx};
use crate::storage::UpdateState;
use crate::utils::{CHANNEL_OFFSET, channel_id_of, get_channel_id};

const SAVE_EVERY: Duration = Duration::from_secs(10);
// How many more updates of a burst are taken before the loop looks at its timers and the other things it waits for.
const BURST: usize = 32;
// How long `stop` waits for Telegram to answer about a channel whose missed updates are still to be fetched.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);

/// A `recover_gaps` call for the running dispatcher to carry out.
pub(crate) struct Recover {
    /// `None` for every box; otherwise 0 for the common box and `-100…` ids for channels.
    pub(crate) chats: Option<Vec<i64>>,
    /// Messages, then other updates, that came from the recovery.
    pub(crate) reply: oneshot::Sender<(usize, usize)>,
}

pub(crate) struct Dispatcher {
    client: Client,
    tracker: Tracker,
    saved_at: Instant,
    saved: UpdateState,
    account: u64,
    handling: Handling,
    // Messages and other updates the differences have brought in, counted by `difference.rs`.
    recovered: (usize, usize),
    // Set by `from_now` until the first difference is read whole or given up on: what it brings, and what is pushed
    // meanwhile, dated before this, Telegram may have held from before the run, and it is dropped unseen.
    held_before: Option<i32>,
    // The channels that first difference named as too long, with `held_before` as it was: they are fetched after it
    // closed, and until a channel's fetch is read whole or given up on it filters as the window did.
    held_channels: Vec<(i64, i32)>,
    // Whether fetching what was missed waits while the handlers' waiting room is full; not for `recover_gaps`.
    pauses: bool,
    // The key `resolve` took out of `due` and hasn't read to the end: a fetch cut by `stop` leaves it here.
    fetching: Option<Key>,
    // While a `recover_gaps` is carried out: the channels still to be read only because it asks about them.
    asked: HashSet<i64>,
}

impl Dispatcher {
    pub(crate) fn new(client: Client, state: &types::updates::State) -> Self {
        let mut tracker = Tracker::default();
        tracker.set_state(state);
        Dispatcher::with(client, tracker)
    }

    /// Resumes from `state`, loaded from storage or handed back by an earlier run, which saved or queued it as it
    /// ended; it isn't written again until it moves. A dispatcher from getState starts with nothing saved, so its
    /// starting state is written at the first save.
    pub(crate) fn resume(client: Client, state: UpdateState) -> Self {
        let saved = state.clone();
        let mut dispatcher = Dispatcher::with(client, Tracker { state, due: vec![Key::Pts], ..Tracker::default() });
        dispatcher.saved = saved;
        dispatcher
    }

    /// Starts at `state` without catch-up. A bot's updates.getState names the last update Telegram knows it got, and
    /// the ones after it come again, even those an earlier run handled, so `run` reads them first: those dated
    /// before `since` are dropped, and those dated later, which came in since the run began, reach the handlers.
    /// Updates that carry no date, such as deletions and poll votes, can't be told apart and are dropped too. Until
    /// that first difference is read whole or given up on, pushed updates that move a counter are filtered the same
    /// way, since Telegram pushes what it held again; it holds nothing else, so ones that move none, such as callback
    /// queries and updates with a pts or qts of 0, pass. The channels that difference names as too long are fetched
    /// after it, filtered the same way, and what is skipped there isn't reported either.
    pub(crate) fn from_now(client: Client, state: &types::updates::State, since: i32) -> Self {
        let mut tracker = Tracker { due: vec![Key::Pts], ..Tracker::default() };
        tracker.set_state(state);
        let mut dispatcher = Dispatcher::with(client, tracker);
        dispatcher.held_before = Some(since);
        dispatcher
    }

    fn with(client: Client, mut tracker: Tracker) -> Self {
        tracker.touch(Instant::now());
        let account = client.0.account.load(Ordering::Relaxed);
        let handling = Handling::new(&client);
        let saved = Default::default();
        Dispatcher {
            client,
            tracker,
            saved_at: Instant::now(),
            saved,
            account,
            handling,
            recovered: (0, 0),
            held_before: None,
            held_channels: Vec::new(),
            pauses: false,
            fetching: None,
            asked: HashSet::new(),
        }
    }

    fn same_account(&self) -> bool {
        self.client.0.account.load(Ordering::Relaxed) == self.account
    }

    /// `true` when `Client::stop` ended it, after the running handlers finished or, at the deadline
    /// `Client::stop_with_timeout` set, were cancelled; `false` when the connection did.
    pub(crate) async fn run(&mut self, updates: &mut UpdatesRx) -> bool {
        let mut stop = self.client.0.stop.subscribe();
        self.client.0.handlers.listeners.open();
        let (requests, mut recoveries) = mpsc::unbounded_channel();
        *self.client.0.recover.lock().unwrap_or_else(PoisonError::into_inner) = Some(requests);
        // Whether the state may have moved since it was last compared with the saved one. Comparing them can walk every
        // channel, so it is done when a save is due, not on every turn.
        let mut moved = true;
        loop {
            // Also after a handler ended: a full waiting room may have left something due.
            if !self.tracker.due.is_empty() || self.tracker.refetch {
                moved = true;
                self.pauses = true;
                unless_stopped(&mut stop, self.resolve()).await;
            }
            self.dispatch_ready();
            // Saved at most SAVE_EVERY after it moved, the loop waking for it when no update does, even with the
            // handlers' waiting room full, and on drop: a crash replays what the handlers were handed in the last
            // SAVE_EVERY and the store's flush interval, not a burst handled long before a quiet spell. Peers are
            // written by the store on its own timer.
            if self.saved_at.elapsed() >= SAVE_EVERY {
                self.saved_at = Instant::now();
                if std::mem::take(&mut moved) && self.tracker.state != self.saved && self.same_account() {
                    self.client.0.save_state_in_background(&self.tracker.state);
                    self.saved = self.tracker.state.clone();
                }
            }
            let save_at = moved.then_some(self.saved_at + SAVE_EVERY);
            let save = async {
                match save_at {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            let deadline = self.tracker.deadline();
            let next = async {
                match deadline {
                    Some(deadline) => tokio::time::timeout_at(deadline, updates.recv()).await,
                    None => Ok(updates.recv().await),
                }
            };
            // With a handler cap and the waiting room full, updates wait in the update queue instead.
            let full = self.handling.tasks.full();
            // A handler ended after `resolve` found the room full: nothing below would wake the loop for what it left.
            let refetch = self.tracker.refetch;
            let left = self.tracker.due.iter().any(|&key| !(refetch && key == Key::Pts));
            if left && !full && !*stop.borrow() {
                continue;
            }
            let next = tokio::select! {
                biased;
                // The watch guard `wait_for` returns isn't Send, so it is dropped before awaiting the handlers.
                _ = async { drop(stop.wait_for(|stopped| *stopped).await) } => {
                    // A handler waiting on `recover_gaps` would hold up `finish` for ever: nothing answers it any
                    // more, so the callers still queued get `Disconnected` and later ones are refused.
                    *self.client.0.recover.lock().unwrap_or_else(PoisonError::into_inner) = None;
                    recoveries.close();
                    while recoveries.try_recv().is_ok() {}
                    // Before waiting: a handler parked in `listen` would otherwise hold `stop` up to its timeout.
                    self.client.0.handlers.listeners.close();
                    let mut left = self.missed_channels();
                    if !left.is_empty() {
                        let client = self.client.clone();
                        tokio::select! {
                            biased;
                            () = self.finish_channels(&mut left) => {}
                            () = deadline_passed(&client, &mut stop) => self.add_missed(&mut left),
                        }
                    }
                    self.give_up(&left);
                    self.finish_handlers(&mut stop).await;
                    // A held seq batch has moved no counter, so the state saved is the one from before it: with
                    // catch-up the next start's getDifference returns its account-level updates, while a channel
                    // update in it comes back only through that channel's own difference, from a stored pts and a
                    // later gap.
                    if self.same_account() {
                        self.client.0.save_state(&self.tracker.state).await;
                        self.saved = self.tracker.state.clone();
                    }
                    return true;
                }
                next = next, if !full => next,
                () = self.handling.tasks.one_done(), if full => continue,
                // The save itself is at the top of the loop.
                () = save => continue,
                // After the updates, and one request a turn, so a tight `recover_gaps` loop can't starve them.
                Some(request) = recoveries.recv() => {
                    // Cut by `stop`, it drops the request, and its caller gets `Disconnected` as the queued ones do.
                    unless_stopped(&mut stop, self.recover(request)).await;
                    moved = true;
                    continue;
                }
                () = self.client.0.handlers.listeners.returned().notified() => {
                    self.redeliver();
                    continue;
                }
            };
            moved = true;
            match next {
                Ok(Some(incoming)) => {
                    self.process(incoming);
                    // The rest of a burst, without setting up the wait above for each update.
                    for _ in 0..BURST {
                        if !self.tracker.due.is_empty() || self.tracker.refetch {
                            break;
                        }
                        self.dispatch_ready();
                        if self.handling.tasks.full() || *stop.borrow() {
                            break;
                        }
                        // `recv`, so that tokio still makes a long burst give way to the other tasks.
                        let more = tokio::select! {
                            biased;
                            more = updates.recv() => more,
                            () = std::future::ready(()) => break,
                        };
                        // At the end of the stream the loop's own `recv` says so again.
                        let Some(incoming) = more else { break };
                        self.process(incoming);
                    }
                }
                Ok(None) => {
                    // The connection is gone for good: save here, since the next save is on drop, which a crash skips.
                    if self.same_account() {
                        self.client.0.save_state(&self.tracker.state).await;
                        self.saved = self.tracker.state.clone();
                    }
                    return false;
                }
                Err(_) => self.tracker.expire(Instant::now()),
            }
        }
    }

    /// Waits for the running handlers, up to the deadline `stop_with_timeout` set, even one set after `stop`; at it,
    /// those left are cancelled and reported.
    async fn finish_handlers(&mut self, stop: &mut watch::Receiver<bool>) {
        tokio::select! {
            () = self.handling.tasks.finish() => return,
            () = deadline_passed(&self.client, stop) => {}
        }
        self.handling.tasks.abandon().await;
    }

    /// Takes out the channels known to have missed updates when `stop` came. The state saved is past the difference
    /// that named them, so nothing names them again at the next start. The account's own difference starts again
    /// from that state, and channels only `recover_gaps` asked about aren't known to have missed anything.
    fn missed_channels(&mut self) -> Vec<i64> {
        let asked = std::mem::take(&mut self.asked);
        let keys = self.tracker.due.drain(..).chain(self.fetching.take());
        keys.filter_map(Key::channel).filter(|id| !asked.contains(id)).collect()
    }

    fn add_missed(&mut self, left: &mut Vec<i64>) {
        for id in self.missed_channels() {
            if !left.contains(&id) {
                left.push(id);
            }
        }
    }

    /// Fetches the channels in `left`, last first, and takes out those read or handed to a retry. It ends early when
    /// Telegram doesn't answer about one; a full waiting room is waited for, as `run` does. Dropped halfway, it leaves
    /// the one it was at to `missed_channels`.
    async fn finish_channels(&mut self, left: &mut Vec<i64>) {
        self.pauses = true;
        while !left.is_empty() {
            while self.handling.tasks.full() {
                self.handling.tasks.one_done().await;
            }
            let Some(id) = left.pop() else { return };
            let from = self.tracker.state.channels.get(&id).copied();
            self.tracker.mark(Key::Channel(id));
            let answered = tokio::time::timeout(ANSWER_WITHIN, self.resolve()).await.is_ok();
            self.dispatch_ready();
            // This one when it isn't read to its end, and any a batch applied meanwhile named.
            self.add_missed(left);
            if !answered && self.tracker.state.channels.get(&id).copied() == from {
                return;
            }
        }
    }

    /// Reports the channels `stop` left unread, those waiting for a retry included; as elsewhere, not for what came
    /// before a run without catch-up.
    fn give_up(&self, left: &[i64]) {
        // The error a retry waits for was reported when it came.
        if !left.is_empty() {
            self.report(Err(Error::Timeout));
        }
        let retried = self.tracker.retries.iter().filter_map(|&(_, key)| key.channel());
        let retried = retried.filter(|id| !left.contains(id));
        for id in left.iter().copied().chain(retried) {
            self.client.0.caches.evict_skipped(id);
            if !self.held_channels.iter().any(|&(held, _)| held == id) {
                let pts = self.tracker.state.channels.get(&id).copied().unwrap_or(0);
                self.skipped(Key::Channel(id), pts, pts, SkipReason::GaveUp);
            }
        }
    }

    /// Marks what was asked for as due and resolves it now, so the counts include whatever else was already due; the
    /// updates it finds reach the handlers page by page, the last page's on the next turn.
    async fn recover(&mut self, request: Recover) {
        // First, as it may apply a held batch: the channels that names are known to have missed updates.
        self.refetch_if_asked().await;
        let t = &mut self.tracker;
        let before = t.due.len();
        match request.chats {
            None => {
                t.mark(Key::Pts);
                let channels: Vec<i64> = t.state.channels.keys().copied().collect();
                channels.into_iter().for_each(|id| t.mark(Key::Channel(id)));
            }
            Some(chats) => {
                // Read last: the channels it names are known to have missed updates, unlike those asked about here.
                if chats.contains(&0) {
                    t.mark(Key::Pts);
                }
                for chat in chats {
                    if chat <= -CHANNEL_OFFSET && t.state.channels.contains_key(&channel_id_of(chat)) {
                        // Only `-100…` ids are channels; a user's or group's id names no box.
                        t.mark(Key::Channel(channel_id_of(chat)));
                    }
                }
            }
        }
        self.asked = t.due[before..].iter().filter_map(|key| key.channel()).collect();
        let before = self.recovered;
        // Read to the end even with the waiting room full: the caller may be a handler, and the slot it holds while it
        // waits here may be the one the room waits for.
        self.pauses = false;
        self.resolve().await;
        self.asked.clear();
        // The caller may have stopped waiting.
        let _ = request.reply.send((self.recovered.0 - before.0, self.recovered.1 - before.1));
    }

    fn process(&mut self, incoming: Incoming) {
        let quiet = incoming.from_request;
        let t = &mut self.tracker;
        if !quiet {
            t.touch(Instant::now());
        }
        match incoming.updates {
            base::Updates::UpdatesTooLong => t.mark(Key::Pts),
            base::Updates::UpdateShortMessage(u) => t.short(u.pts, u.pts_count, quiet),
            base::Updates::UpdateShortChatMessage(u) => t.short(u.pts, u.pts_count, quiet),
            base::Updates::UpdateShortSentMessage(u) => t.short(u.pts, u.pts_count, true),
            base::Updates::UpdateShort(u) => t.update(u.update, &Arc::default(), quiet),
            base::Updates::Updates(u) => {
                let entities = Arc::new(Entities::new(&self.client, u.users, u.chats));
                t.batch(u.updates, entities, (u.date, u.seq, u.seq), quiet);
            }
            base::Updates::UpdatesCombined(u) => {
                let entities = Arc::new(Entities::new(&self.client, u.users, u.chats));
                t.batch(u.updates, entities, (u.date, u.seq_start, u.seq), quiet);
            }
        }
    }

    /// Whether to leave the rest of what was missed for when a handler has ended: its updates would pile up in memory.
    fn paused(&mut self) -> bool {
        self.pauses && self.handling.tasks.full()
    }

    async fn resolve(&mut self) {
        // While the state is to come again from getState, a difference from the pts held can only fail or read the
        // old numbering: it stays due, and `Tracker::deadline` wakes the loop for getState's next try.
        loop {
            // Before any getDifference, which would otherwise start from the old numbering; also after one whose
            // settling applied a held batch carrying updatePtsChanged: nothing else would wake the loop for it.
            self.refetch_if_asked().await;
            // What is due stays due, for the loop in `run`.
            if self.paused() {
                break;
            }
            let refetch = self.tracker.refetch;
            let Some(i) = self.tracker.due.iter().rposition(|&key| !(refetch && key == Key::Pts)) else { break };
            let key = self.tracker.due.remove(i);
            // Nothing waits in `ready` across an await: a dropped `run` would hand back a state past updates no
            // handler saw.
            self.dispatch_ready();
            self.fetching = Some(key);
            let read = match key {
                Key::Channel(id) => self.channel_difference(id).await,
                _ => self.difference().await,
            };
            self.fetching = None;
            // Neither whole nor given up on, so nothing is settled yet: the next fetch goes on from the last page.
            if matches!(read, Ok(Read::Paused)) {
                self.tracker.mark(key);
                break;
            }
            if let Key::Channel(id) = key {
                self.asked.remove(&id);
            }
            let result = read.map(|_| ());
            let skipped = self.tracker.recover(&result, key);
            let invalid = result.as_ref().err().is_some_and(|e| e.is("PERSISTENT_TIMESTAMP_INVALID"));
            if let Key::Channel(id) = key {
                // https://core.telegram.org/method/updates.getChannelDifference: PERSISTENT_TIMESTAMP_INVALID says
                // the pts kept for the channel is wrong, so asking from it fails every time. Forgotten, it is
                // started again by the next update pushed for the channel; nothing is fetched, so nothing
                // old comes back as new. An old update Telegram sends again can then be delivered once more, and what
                // came between the forgotten pts and the next push is never fetched.
                if invalid {
                    self.tracker.forget(id);
                }
                if !self.tracker.retries.iter().any(|(_, k)| *k == key) {
                    self.held_channels.retain(|&(held, _)| held != id);
                }
            }
            // Read whole or given up on: either way what Telegram held is settled, so the window closes, after what
            // settling released went through it.
            let settled = !matches!(key, Key::Channel(_)) && !self.tracker.retries.iter().any(|(_, k)| *k == key);
            if settled && self.held_before.is_some() {
                self.dispatch_ready();
                self.held_before = None;
            }
            self.report(result);
            for s in skipped {
                // Edits and deletions were among what is given up on, so the cached messages may be out of date.
                self.client.0.caches.evict_skipped(if let Key::Channel(id) = s.key { id } else { 0 });
                self.skipped(s.key, s.from, s.to, s.reason);
            }
            // https://core.telegram.org/method/updates.getDifference: the same error for the account's own box. Its
            // state comes again from updates.getState on the next turn: what is pushed meanwhile
            // would otherwise be offered to the wrong pts. Giving up released what was held, so `restate` has none of
            // it to drop. The loss stays reported once, as above, with no size beyond what was held: Telegram called
            // the pts invalid, so the stretch from it to getState's pts needn't hold any update.
            if invalid && !matches!(key, Key::Channel(_)) {
                self.tracker.refetch = true;
            }
        }
    }

    /// updates.getState, when updatePtsChanged or a refused pts asked for it and no wait after a failed one runs.
    /// Meanwhile updates keep flowing, judged against the pts the client has.
    async fn refetch_if_asked(&mut self) {
        if self.tracker.refetch_now(Instant::now()) {
            // What giving up on a difference released goes out first: nothing waits in `ready` across an await.
            self.dispatch_ready();
            let result = self.refetch_state().await;
            // A failure is reported like a failed difference and asked again once its wait ran out.
            self.tracker.refetched(&result, Instant::now());
            self.report(result);
        }
    }

    fn report(&self, result: Result<()>) {
        if let Err(error) = result {
            self.client.0.events.emit(ClientEvent::DifferenceFailed { error: Arc::new(error) });
        }
    }

    fn skipped(&self, key: Key, from: i32, to: i32, reason: SkipReason) {
        let chat_id = match key {
            Key::Channel(id) => Some(get_channel_id(id)),
            _ => None,
        };
        self.client.0.events.emit(ClientEvent::UpdatesSkipped { chat_id, from, to, reason });
    }

    /// Hands every update the tracker has released to the handlers, in order.
    fn dispatch_ready(&mut self) {
        let held_before = self.held_before;
        for (update, entities) in std::mem::take(&mut self.tracker.ready) {
            // Telegram pushes what it held again, so until a difference is read, a pushed update may be held too.
            if held_before.is_some_and(|since| difference::held(&update, since)) {
                continue;
            }
            self.dispatch(update, &entities);
        }
    }

    fn dispatch(&mut self, update: base::Update, entities: &Arc<Entities>) {
        self.handling.deliver(&self.client, update, entities);
    }

    /// Routes again the updates listeners were handed but dropped before reading.
    fn redeliver(&mut self) {
        self.handling.redeliver(&self.client);
    }
}

/// Returns once the deadline `stop_with_timeout` set has passed, also one set meanwhile.
async fn deadline_passed(client: &Client, stop: &mut watch::Receiver<bool>) {
    loop {
        let deadline = *client.0.stop_deadline.lock().unwrap_or_else(PoisonError::into_inner);
        let expired = async {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = expired => return,
            Ok(()) = stop.changed() => {}
        }
    }
}

/// Awaits `step`, or drops it as soon as `stop` comes: a server that doesn't answer would hold `run` up for a request
/// timeout, and once more for each channel due. A fetch dropped this way moved no counter past what the handlers got;
/// `missed_channels` finds the channels it leaves.
async fn unless_stopped(stop: &mut watch::Receiver<bool>, step: impl Future<Output = ()>) {
    tokio::select! {
        biased;
        // The guard `wait_for` returns isn't Send, so it is dropped here.
        _ = async { drop(stop.wait_for(|stopped| *stopped).await) } => {}
        () = step => {}
    }
}

/// What hands released updates to the handlers: the routes as last read, and the handler tasks. A running
/// dispatcher has one; so has a test client, for the updates it is fed.
pub(crate) struct Handling {
    router: Arc<Router>,
    generation: u64,
    pub(crate) tasks: Tasks,
}

impl Handling {
    pub(crate) fn new(client: &Client) -> Self {
        let generation = client.0.handlers.generation();
        let router = client.0.handlers.current();
        let mut tasks = Tasks::new(client.0.ordered, client.0.handler_permits.clone());
        tasks.on_error = router.on_error.clone();
        tasks.events = client.0.events.clone();
        Handling { router, generation, tasks }
    }

    /// Hands one update to the listeners and handlers.
    pub(crate) fn deliver(&mut self, client: &Client, update: base::Update, entities: &Arc<Entities>) {
        let message = match &update {
            base::Update::UpdateNewMessage(u) => Some(&u.message),
            base::Update::UpdateNewChannelMessage(u) => Some(&u.message),
            base::Update::UpdateEditMessage(u) => Some(&u.message),
            base::Update::UpdateEditChannelMessage(u) => Some(&u.message),
            _ => None,
        };
        if let Some(message) = message {
            entities.remember_min_peers(client, message);
        }
        client.stop_stream(&update);
        self.refresh(client);
        self.router.dispatch(client, update, entities, &mut self.tasks);
    }

    /// Routes again the updates listeners were handed but dropped before reading.
    pub(crate) fn redeliver(&mut self, client: &Client) {
        self.refresh(client);
        self.router.redeliver(client, &mut self.tasks);
    }

    /// Takes the routes registered since they were last read.
    fn refresh(&mut self, client: &Client) {
        let handlers = &client.0.handlers;
        let generation = handlers.generation();
        if generation != self.generation {
            (self.router, self.generation) = (handlers.current(), generation);
            self.tasks.on_error = self.router.on_error.clone();
        }
    }
}

impl Drop for Dispatcher {
    fn drop(&mut self) {
        self.client.0.handlers.listeners.close();
        *self.client.0.recover.lock().unwrap_or_else(PoisonError::into_inner) = None;
        if self.same_account() && self.tracker.state != self.saved {
            // A run dropped, not stopped, before it saved: queued for the store's next flush, so the next `resume`,
            // which takes the state handed back for one the store has, doesn't leave it unwritten until close.
            self.client.0.save_state_in_background(&self.tracker.state);
        }
        let Ok(mut state) = self.client.0.state.lock() else { return };
        if self.same_account() {
            *state = Some(std::mem::take(&mut self.tracker.state));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::{ClientEvent, Dispatcher, Entities, Incoming, Key, SkipReason, base, types};
    use crate::Client;
    use crate::dispatcher::cache::Caches;
    use crate::dispatcher::listeners::tests::until_waiting;
    use crate::errors::{Error, RpcError};
    use crate::raw::{Identifiable, Serializable};
    use crate::session::{Session, UpdatesRx};
    use crate::storage::{Recording, Storage, UpdateState};
    use crate::types::{Message, RawUpdate};
    use crate::utils::{get_channel_id, get_peer};

    fn state() -> types::updates::State {
        types::updates::State { pts: 1, qts: 0, date: 0, seq: 0, unread_count: 0 }
    }

    #[test]
    fn failed_differences_are_reported() {
        let client = Client::offline();
        let events = client.0.events.record();
        let d = Dispatcher::new(client, &state());
        d.report(Ok(()));
        d.report(Err(Error::Disconnected));
        let got: Vec<ClientEvent> = events.try_iter().collect();
        assert!(
            matches!(&got[..], [ClientEvent::DifferenceFailed { error }] if matches!(**error, Error::Disconnected)),
            "{got:?}"
        );
    }

    #[tokio::test]
    async fn min_senders_are_cached_with_no_handlers() {
        let client = Client::offline();
        let channel = get_channel_id(9);
        let chat = types::InputPeerChannel { channel_id: 9, access_hash: 1 };
        let chat = base::InputPeer::InputPeerChannel(Box::new(chat));
        client.0.peers.lock().unwrap().insert(channel, chat.clone());
        let mut buf = Vec::new();
        (1u32 << 20).serialize(&mut buf);
        0u32.serialize(&mut buf);
        7i64.serialize(&mut buf);
        let min_user = types::User::deserialize_bare(&mut &buf[..]).unwrap();
        let entities = Arc::new(Entities::new(&client, vec![base::User::User(Box::new(min_user))], Vec::new()));
        let mut d = Dispatcher::new(client.clone(), &state());
        let sent_by_7 = || {
            let mut message = Message::bare(42, get_peer(channel), 0);
            message.from_id = Some(get_peer(7));
            let message = base::Message::Message(Box::new(message));
            let update = types::UpdateNewChannelMessage { message, pts: 0, pts_count: 0 };
            base::Update::UpdateNewChannelMessage(Box::new(update))
        };

        d.dispatch(sent_by_7(), &entities);
        let from_message = types::InputPeerUserFromMessage { peer: chat.clone(), msg_id: 42, user_id: 7 };
        let from_message = base::InputPeer::InputPeerUserFromMessage(Box::new(from_message));
        assert_eq!(client.resolve_peer(7).await.unwrap(), from_message);
        let user = types::InputUserFromMessage { peer: chat, msg_id: 42, user_id: 7 };
        let user = base::InputUser::InputUserFromMessage(Box::new(user));
        assert_eq!(client.resolve_user(&7.into()).await.unwrap(), user);

        let full = base::InputPeer::InputPeerUser(Box::new(types::InputPeerUser { user_id: 7, access_hash: 5 }));
        client.0.peers.lock().unwrap().insert(7, full.clone());
        d.dispatch(sent_by_7(), &entities);
        assert_eq!(client.resolve_peer(7).await.unwrap(), full);
    }

    #[tokio::test]
    async fn a_failed_channel_page_does_not_replay_the_pages_before_it() {
        let page = types::updates::ChannelDifference {
            topics: None,
            r#final: false,
            pts: 5,
            timeout: None,
            new_messages: vec![base::Message::Message(Box::new(Message::bare(42, get_peer(get_channel_id(7)), 0)))],
            other_updates: Vec::new(),
            chats: Vec::new(),
            users: Vec::new(),
        };
        let page = base::updates::ChannelDifference::ChannelDifference(Box::new(page));
        let refused = || Err(Error::Rpc(RpcError::parse(400, "CHANNEL_BROKEN")));
        let (client, _sent) = Client::scripted_raw(vec![Ok(page.to_bytes()), refused()]);
        let seen = raw_updates(&client);
        let peer = types::InputPeerChannel { channel_id: 7, access_hash: 1 };
        client.0.peers.lock().unwrap().insert(get_channel_id(7), base::InputPeer::InputPeerChannel(Box::new(peer)));
        let mut d = Dispatcher::new(client, &state());
        d.tracker.state.channels.insert(7, 1);
        assert!(d.channel_difference(7).await.is_err());
        settle().await;
        // The first page's message went to the handlers before the second page was asked for.
        let handled = seen.lock().unwrap().len();
        assert_eq!((d.tracker.state.channels[&7], d.tracker.ready.len(), handled), (5, 0, 1));
    }

    fn full_topic() -> base::ForumTopic {
        let notify_settings = types::PeerNotifySettings {
            show_previews: None,
            silent: None,
            mute_until: None,
            ios_sound: None,
            android_sound: None,
            other_sound: None,
            stories_muted: None,
            stories_hide_sender: None,
            stories_ios_sound: None,
            stories_android_sound: None,
            stories_other_sound: None,
        };
        base::ForumTopic::ForumTopic(Box::new(types::ForumTopic {
            short: false,
            id: 6,
            peer: get_peer(get_channel_id(9)),
            title: "t".into(),
            date: 1,
            top_message: 6,
            my: true,
            closed: false,
            pinned: false,
            hidden: false,
            title_missing: false,
            icon_color: 0,
            icon_emoji_id: None,
            read_inbox_max_id: 0,
            read_outbox_max_id: 0,
            unread_count: 0,
            unread_mentions_count: 0,
            unread_reactions_count: 0,
            unread_poll_votes_count: 0,
            from_id: get_peer(7),
            notify_settings: base::PeerNotifySettings::PeerNotifySettings(Box::new(notify_settings)),
            draft: None,
        }))
    }

    #[tokio::test]
    async fn updates_difference_topics_are_cached() {
        let difference = types::updates::Difference {
            topics: Some(vec![full_topic()]),
            new_messages: Vec::new(),
            new_encrypted_messages: Vec::new(),
            other_updates: Vec::new(),
            chats: Vec::new(),
            users: Vec::new(),
            state: base::updates::State::State(Box::new(types::updates::State { pts: 2, ..state() })),
        };
        let difference = base::updates::Difference::Difference(Box::new(difference));
        let (mut client, _sent) = Client::scripted_raw(vec![Ok(difference.to_bytes())]);
        Arc::get_mut(&mut client.0).unwrap().caches = Caches::new(0, 10);
        let mut d = Dispatcher::new(client.clone(), &state());
        deliver(&mut d, base::Updates::UpdatesTooLong).await;

        let topic = client.0.caches.topic(get_channel_id(9), 6);
        assert_eq!(topic.map(|t| t.is_short), Some(false));
    }

    #[tokio::test]
    async fn a_repeated_channel_difference_page_delivers_its_messages_then_gives_up() {
        let page = types::updates::ChannelDifference {
            topics: None,
            r#final: false,
            pts: 1,
            timeout: None,
            new_messages: vec![base::Message::Message(Box::new(Message::bare(42, get_peer(get_channel_id(9)), 0)))],
            other_updates: Vec::new(),
            chats: Vec::new(),
            users: Vec::new(),
        };
        let page = base::updates::ChannelDifference::ChannelDifference(Box::new(page));
        let (client, mut sent) = Client::scripted_raw(vec![Ok(page.to_bytes())]);
        let seen = raw_updates(&client);
        let peer = types::InputPeerChannel { channel_id: 9, access_hash: 1 };
        client.0.peers.lock().unwrap().insert(get_channel_id(9), base::InputPeer::InputPeerChannel(Box::new(peer)));
        let mut d = Dispatcher::new(client, &state());
        d.tracker.state.channels.insert(9, 1);
        // The page names the pts the request began from and is not final: asked again, it would be the same page.
        let result = d.channel_difference(9).await;
        assert!(result.is_err(), "{result:?}");
        settle().await;
        assert_eq!((d.recovered.0, seen.lock().unwrap().len()), (1, 1), "the page's message was lost");
        let id = u32::from_le_bytes(sent.try_recv().unwrap()[..4].try_into().unwrap());
        assert_eq!(id, crate::raw::functions::updates::GetChannelDifference::CONSTRUCTOR_ID);
        assert!(sent.try_recv().is_err(), "the page was asked for again");
    }

    #[tokio::test]
    async fn channel_difference_topics_are_cached() {
        let page = types::updates::ChannelDifference {
            topics: Some(vec![full_topic()]),
            r#final: true,
            pts: 7,
            timeout: None,
            new_messages: Vec::new(),
            other_updates: Vec::new(),
            chats: Vec::new(),
            users: Vec::new(),
        };
        let page = base::updates::ChannelDifference::ChannelDifference(Box::new(page));
        let (mut client, _sent) = Client::scripted_raw(vec![Ok(page.to_bytes())]);
        Arc::get_mut(&mut client.0).unwrap().caches = Caches::new(0, 10);
        let peer = types::InputPeerChannel { channel_id: 9, access_hash: 1 };
        client.0.peers.lock().unwrap().insert(get_channel_id(9), base::InputPeer::InputPeerChannel(Box::new(peer)));
        let mut d = Dispatcher::new(client.clone(), &state());
        d.tracker.state.channels.insert(9, 1);
        d.channel_difference(9).await.unwrap();

        let topic = client.0.caches.topic(get_channel_id(9), 6);
        assert_eq!(topic.map(|t| t.is_short), Some(false));
    }

    #[tokio::test]
    async fn too_long_channel_differences_cache_their_topics() {
        let page = types::updates::ChannelDifferenceTooLong {
            topics: Some(vec![full_topic()]),
            r#final: true,
            timeout: None,
            dialog: dialog(9, 50),
            messages: Vec::new(),
            chats: Vec::new(),
            users: Vec::new(),
        };
        let page = base::updates::ChannelDifference::ChannelDifferenceTooLong(Box::new(page));
        let (mut client, _sent) = Client::scripted_raw(vec![Ok(page.to_bytes())]);
        Arc::get_mut(&mut client.0).unwrap().caches = Caches::new(0, 10);
        let peer = types::InputPeerChannel { channel_id: 9, access_hash: 1 };
        client.0.peers.lock().unwrap().insert(get_channel_id(9), base::InputPeer::InputPeerChannel(Box::new(peer)));
        let mut d = Dispatcher::new(client.clone(), &state());
        d.tracker.state.channels.insert(9, 1);
        d.channel_difference(9).await.unwrap();

        let topic = client.0.caches.topic(get_channel_id(9), 6);
        assert_eq!(topic.map(|t| t.is_short), Some(false));
    }

    #[tokio::test(start_paused = true)]
    async fn a_flood_wait_on_get_difference_is_returned_not_slept() {
        let flood = Error::Rpc(RpcError::parse(420, "FLOOD_WAIT_30"));
        let (client, mut sent) = Client::scripted_raw(vec![Err(flood)]);
        let mut d = Dispatcher::new(client, &state());
        let result = d.difference().await;
        assert!(matches!(&result, Err(Error::Rpc(e)) if e.code == 420), "{result:?}");
        let id = u32::from_le_bytes(sent.try_recv().unwrap()[..4].try_into().unwrap());
        assert_eq!(id, crate::raw::functions::updates::GetDifference::CONSTRUCTOR_ID);
        assert!(sent.try_recv().is_err());
    }

    fn user(id: i64) -> base::User {
        let mut buf = Vec::new();
        0u32.serialize(&mut buf);
        0u32.serialize(&mut buf);
        id.serialize(&mut buf);
        base::User::User(Box::new(types::User::deserialize_bare(&mut &buf[..]).unwrap()))
    }

    fn channel(id: i64) -> base::Chat {
        let mut buf = Vec::new();
        0u32.serialize(&mut buf);
        0u32.serialize(&mut buf);
        id.serialize(&mut buf);
        "c".to_owned().serialize(&mut buf);
        base::ChatPhoto::ChatPhotoEmpty.serialize(&mut buf);
        0i32.serialize(&mut buf);
        base::Chat::Channel(Box::new(types::Channel::deserialize_bare(&mut &buf[..]).unwrap()))
    }

    fn new_message(pts: i32) -> base::Update {
        let message = base::Message::Message(Box::new(Message::bare(1, get_peer(get_channel_id(9)), 0)));
        base::Update::UpdateNewMessage(Box::new(types::UpdateNewMessage { message, pts, pts_count: 1 }))
    }

    fn raw_updates(client: &Client) -> Arc<Mutex<Vec<RawUpdate>>> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        client.on_raw_update(move |_, update| {
            log.lock().unwrap().push(update);
            async { Ok(()) }
        });
        seen
    }

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    async fn deliver(d: &mut Dispatcher, updates: base::Updates) {
        d.process(Incoming { updates, from_request: false });
        d.resolve().await;
        for (update, entities) in std::mem::take(&mut d.tracker.ready) {
            d.dispatch(update, &entities);
        }
        settle().await;
    }

    #[tokio::test]
    async fn an_update_in_a_reply_and_on_the_stream_runs_once() {
        for reply_first in [true, false] {
            let client = Client::offline();
            let seen = raw_updates(&client);
            let (tx, mut rx) = UpdatesRx::channel_with(client.0.events.clone());
            let mut d = Dispatcher::new(client.clone(), &state());
            let copy = || {
                let updates =
                    types::Updates { updates: vec![new_message(2)], users: vec![], chats: vec![], date: 0, seq: 0 };
                base::Updates::Updates(Box::new(updates))
            };
            if reply_first {
                client.feed_updates(copy());
            }
            tx.send(Incoming { updates: copy(), from_request: false }).await.unwrap();
            if !reply_first {
                d.process(rx.recv().await.unwrap());
                client.feed_updates(copy());
            }
            for _ in 0..if reply_first { 2 } else { 1 } {
                // Only a guard against a copy that never comes; nothing asserts on the time.
                let wait = rx.recv();
                let incoming = tokio::time::timeout(std::time::Duration::from_secs(5), wait).await;
                d.process(incoming.expect("the reply's copy never arrived").unwrap());
            }
            d.resolve().await;
            for (update, entities) in std::mem::take(&mut d.tracker.ready) {
                d.dispatch(update, &entities);
            }
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
            // A reply's copy only moves the counters, as for any request's answer; the stream's copy is what a
            // handler sees. Either way pts moves once and nothing is asked of getDifference.
            let handled = seen.lock().unwrap().len();
            let counted = (d.tracker.state.pts, d.tracker.due.is_empty());
            assert_eq!((handled, counted), (usize::from(!reply_first), (2, true)), "reply first: {reply_first}");
        }
    }

    #[tokio::test]
    async fn raw_updates_carry_their_users_and_chats() {
        let client = Client::offline();
        let seen = raw_updates(&client);
        let mut d = Dispatcher::new(client.clone(), &state());
        let updates = types::Updates {
            updates: vec![new_message(2)],
            users: vec![user(7), user(3)],
            chats: vec![channel(9)],
            date: 0,
            seq: 0,
        };
        deliver(&mut d, base::Updates::Updates(Box::new(updates))).await;

        let seen = seen.lock().unwrap();
        let [update] = &seen[..] else { panic!("{seen:?}") };
        assert_eq!(update.constructor_id(), types::UpdateNewMessage::CONSTRUCTOR_ID);
        assert_eq!(update.user_ids().collect::<Vec<_>>(), [3, 7]);
        assert_eq!(update.chat_ids().collect::<Vec<_>>(), [get_channel_id(9)]);
        assert_eq!(update.user(7).map(|u| u.id), Some(7));
        assert_eq!(update.chat(get_channel_id(9)).map(|c| c.id), Some(get_channel_id(9)));
        assert!(update.user(8).is_none() && update.chat(get_channel_id(8)).is_none());
        #[cfg(feature = "json")]
        {
            use crate::raw::ToJson;
            let mut json = String::new();
            update.to_json(&mut json);
            let (update, users) = (new_message(2).json(), [user(3).json(), user(7).json()]);
            let expected =
                format!(r#"{{"update":{update},"users":[{}],"chats":[{}]}}"#, users.join(","), channel(9).json());
            assert_eq!(json, expected);
        }
    }

    #[tokio::test]
    async fn short_updates_come_without_users_or_chats() {
        let client = Client::offline();
        let seen = raw_updates(&client);
        let mut d = Dispatcher::new(client.clone(), &state());
        let status = types::UpdateUserStatus { user_id: 7, status: base::UserStatus::UserStatusEmpty };
        let update = types::UpdateShort { update: base::Update::UpdateUserStatus(Box::new(status)), date: 0 };
        deliver(&mut d, base::Updates::UpdateShort(Box::new(update))).await;

        let seen = seen.lock().unwrap();
        let [update] = &seen[..] else { panic!("{seen:?}") };
        assert_eq!((update.user_ids().count(), update.chat_ids().count()), (0, 0));
        #[cfg(feature = "json")]
        {
            let mut json = String::new();
            update.to_json(&mut json);
            assert!(json.ends_with(r#","users":[],"chats":[]}"#), "{json}");
        }
    }

    #[tokio::test]
    async fn missed_updates_bring_their_users_to_raw_handlers() {
        let difference = types::updates::Difference {
            topics: None,
            new_messages: Vec::new(),
            new_encrypted_messages: Vec::new(),
            other_updates: vec![new_message(2)],
            chats: Vec::new(),
            users: vec![user(5), user(4)],
            state: base::updates::State::State(Box::new(types::updates::State { pts: 2, ..state() })),
        };
        let difference = base::updates::Difference::Difference(Box::new(difference));
        let (client, _sent) = Client::scripted_raw(vec![Ok(difference.to_bytes())]);
        let seen = raw_updates(&client);
        let mut d = Dispatcher::new(client.clone(), &state());
        deliver(&mut d, base::Updates::UpdatesTooLong).await;

        let seen = seen.lock().unwrap();
        let [update] = &seen[..] else { panic!("{seen:?}") };
        assert_eq!(update.user_ids().collect::<Vec<_>>(), [4, 5]);
    }

    #[tokio::test]
    async fn raw_handlers_share_one_copy_of_the_users_and_chats() {
        let client = Client::offline();
        let (first, second) = (raw_updates(&client), raw_updates(&client));
        let mut d = Dispatcher::new(client.clone(), &state());
        let updates =
            types::Updates { updates: vec![new_message(2)], users: vec![user(3)], chats: Vec::new(), date: 0, seq: 0 };
        deliver(&mut d, base::Updates::Updates(Box::new(updates))).await;

        let (first, second) = (first.lock().unwrap(), second.lock().unwrap());
        assert!(Arc::ptr_eq(&first[0].entities, &second[0].entities));
        assert_eq!(Arc::strong_count(&first[0].entities), 2);
    }

    fn dialog(channel_id: i64, pts: i32) -> base::Dialog {
        let mut buf = Vec::new();
        1u32.serialize(&mut buf);
        get_peer(get_channel_id(channel_id)).serialize(&mut buf);
        for _ in 0..7 {
            0i32.serialize(&mut buf);
        }
        // peerNotifySettings with no flags.
        0x99622c0cu32.serialize(&mut buf);
        0u32.serialize(&mut buf);
        pts.serialize(&mut buf);
        base::Dialog::Dialog(Box::new(types::Dialog::deserialize_bare(&mut &buf[..]).unwrap()))
    }

    fn in_channel(
        replies: Vec<crate::errors::Result<Vec<u8>>>,
        pts: i32,
    ) -> (Dispatcher, std::sync::mpsc::Receiver<ClientEvent>) {
        let (client, _sent) = Client::scripted_raw(replies);
        let channel =
            base::InputPeer::InputPeerChannel(Box::new(types::InputPeerChannel { channel_id: 9, access_hash: 1 }));
        client.0.peers.lock().unwrap().insert(get_channel_id(9), channel);
        let events = client.0.events.record();
        let mut d = Dispatcher::new(client, &state());
        d.tracker.state.channels.insert(9, pts);
        d.tracker.mark(Key::Channel(9));
        (d, events)
    }

    #[tokio::test]
    async fn recovery_counts_messages_then_other_updates() {
        let bare = || base::Message::Message(Box::new(Message::bare(1, get_peer(7), 0)));
        let difference = types::updates::Difference {
            topics: None,
            new_messages: vec![bare(), bare()],
            new_encrypted_messages: Vec::new(),
            other_updates: vec![new_message(2)],
            chats: Vec::new(),
            users: Vec::new(),
            state: base::updates::State::State(Box::new(types::updates::State { pts: 2, ..state() })),
        };
        let difference = base::updates::Difference::Difference(Box::new(difference));
        let (client, _sent) = Client::scripted_raw(vec![Ok(difference.to_bytes())]);
        let mut d = Dispatcher::new(client, &state());
        let (reply, answer) = tokio::sync::oneshot::channel();
        d.recover(super::Recover { chats: None, reply }).await;
        assert_eq!(answer.await.unwrap(), (2, 1));
        // The updates wait for the next turn of `run` to be dispatched.
        assert_eq!(d.tracker.ready.len(), 3);
    }

    // Real time: the store thread answers outside the runtime, which a paused clock would race past.
    #[tokio::test]
    async fn stop_does_not_wait_for_a_handler_stuck_in_recover_gaps() {
        let me = vec![base::User::UserEmpty(types::UserEmpty { id: 1 })];
        let empty = base::updates::Difference::DifferenceEmpty(types::updates::DifferenceEmpty { date: 2, seq: 3 });
        let (client, _sent) = Client::scripted_raw(vec![Ok(me.to_bytes()), Ok(empty.to_bytes())]);
        *client.0.state.lock().unwrap() = Some(UpdateState { pts: 1, date: 1, ..Default::default() });
        let (updates, rx) = UpdatesRx::channel();
        *client.0.updates.lock().await = rx;
        let (started, release) = (Arc::new(tokio::sync::Notify::new()), Arc::new(tokio::sync::Notify::new()));
        let (tx, mut answers) = tokio::sync::mpsc::unbounded_channel();
        client.on_message(crate::filters::all(), {
            let (client, started, release) = (client.clone(), started.clone(), release.clone());
            move |_| {
                let (client, started, release, tx) = (client.clone(), started.clone(), release.clone(), tx.clone());
                async move {
                    started.notify_one();
                    release.notified().await;
                    let _ = tx.send(client.recover_gaps().await);
                    Ok(())
                }
            }
        });
        let run = tokio::spawn({
            let client = client.clone();
            async move { client.run().await }
        });
        let batch = types::Updates { updates: vec![new_message(2)], users: vec![], chats: vec![], date: 0, seq: 0 };
        let incoming = Incoming { updates: base::Updates::Updates(Box::new(batch)), from_request: false };
        updates.send(incoming).await.unwrap();
        started.notified().await;

        // The handler asks only after the stop, so nothing may be left waiting for it.
        client.stop();
        release.notify_one();
        let stopped = tokio::time::timeout(std::time::Duration::from_secs(20), run).await;
        assert!(matches!(stopped, Ok(Ok(Ok(())))), "stop hung on a handler in recover_gaps: {stopped:?}");
        let got = answers.recv().await.expect("the handler never answered");
        assert!(matches!(got, Err(Error::Disconnected | Error::InvalidArgument(_))), "{got:?}");
    }

    #[tokio::test]
    async fn recovery_only_asks_for_the_named_boxes() {
        let page = types::updates::ChannelDifference {
            topics: None,
            r#final: true,
            pts: 5,
            timeout: None,
            new_messages: vec![base::Message::Message(Box::new(Message::bare(42, get_peer(get_channel_id(9)), 0)))],
            other_updates: Vec::new(),
            chats: Vec::new(),
            users: Vec::new(),
        };
        let page = base::updates::ChannelDifference::ChannelDifference(Box::new(page));
        // One reply only: asking for the common box or the unknown channel would fail the test.
        let (mut d, _events) = in_channel(vec![Ok(page.to_bytes())], 1);
        d.tracker.due.clear();
        let (reply, answer) = tokio::sync::oneshot::channel();
        d.recover(super::Recover { chats: Some(vec![get_channel_id(9), get_channel_id(77)]), reply }).await;
        assert_eq!(answer.await.unwrap(), (1, 0));
        assert_eq!(d.tracker.state.channels[&9], 5);
    }

    #[tokio::test]
    async fn recovery_skips_ids_that_are_no_channel() {
        let (client, mut sent) = Client::recording_raw();
        let mut d = Dispatcher::new(client, &state());
        d.tracker.state.channels.insert(9, 1);
        d.tracker.due.clear();
        let (reply, answer) = tokio::sync::oneshot::channel();
        let chats = vec![i64::MAX, 7, -7, -super::CHANNEL_OFFSET + 1, i64::MIN];
        d.recover(super::Recover { chats: Some(chats), reply }).await;
        assert_eq!(answer.await.unwrap(), (0, 0));
        assert!(sent.try_recv().is_err(), "a box was fetched");
    }

    #[tokio::test]
    async fn pts_changed_refetches_the_state() {
        let fresh = types::updates::State { pts: 500, qts: 3, date: 9, seq: 4, unread_count: 0 };
        let fresh = base::updates::State::State(Box::new(fresh));
        let (client, mut sent) = Client::scripted_raw(vec![Ok(fresh.to_bytes())]);
        let seen = raw_updates(&client);
        let mut d = Dispatcher::new(client, &state());
        // Held for a gap under the old numbering.
        d.tracker.update(new_message(3), &Arc::default(), false);
        let short = types::UpdateShort { update: base::Update::UpdatePtsChanged, date: 0 };
        d.process(Incoming { updates: base::Updates::UpdateShort(Box::new(short)), from_request: false });
        d.resolve().await;
        assert_eq!(sent.try_recv().unwrap(), crate::raw::functions::updates::GetState {}.to_bytes());
        assert!(sent.try_recv().is_err(), "more than getState was asked");
        let s = &d.tracker.state;
        assert_eq!((s.pts, s.qts, s.date, s.seq), (500, 3, 9, 4));
        assert!(d.tracker.pending.is_empty() && !d.tracker.refetch);
        // Raw handlers still see it, once: it goes out before getState is awaited.
        settle().await;
        assert!(d.tracker.ready.is_empty());
        let seen = seen.lock().unwrap();
        assert!(matches!(&seen[..], [raw] if matches!(raw.update, base::Update::UpdatePtsChanged)), "{seen:?}");
    }

    #[tokio::test]
    async fn pts_changed_in_a_batch_a_difference_settles_refetches_the_state_at_once() {
        use crate::raw::functions::updates::{GetDifference, GetState};
        // The difference moves seq to 2, so the batch held for seq 3 goes out as it settles.
        let moved = types::updates::State { pts: 11, qts: 0, date: 0, seq: 2, unread_count: 0 };
        let difference = types::updates::Difference {
            topics: None,
            new_messages: Vec::new(),
            new_encrypted_messages: Vec::new(),
            other_updates: Vec::new(),
            chats: Vec::new(),
            users: Vec::new(),
            state: base::updates::State::State(Box::new(moved)),
        };
        let difference = base::updates::Difference::Difference(Box::new(difference));
        let fresh = types::updates::State { pts: 500, qts: 0, date: 0, seq: 5, unread_count: 0 };
        let fresh = base::updates::State::State(Box::new(fresh));
        let (client, mut sent) = Client::scripted_raw(vec![Ok(difference.to_bytes()), Ok(fresh.to_bytes())]);
        let mut d = Dispatcher::new(client, &types::updates::State { pts: 10, seq: 1, ..state() });
        let batch = types::Updates {
            updates: vec![base::Update::UpdatePtsChanged],
            users: Vec::new(),
            chats: Vec::new(),
            date: 0,
            seq: 3,
        };
        d.process(Incoming { updates: base::Updates::Updates(Box::new(batch)), from_request: false });
        deliver(&mut d, base::Updates::UpdatesTooLong).await;

        // getState goes out in the same pass, not on the next update or the idle timeout.
        let difference =
            GetDifference { pts: 10, pts_limit: None, pts_total_limit: None, date: 0, qts: 0, qts_limit: None };
        assert_eq!(sent.try_recv().unwrap(), difference.to_bytes());
        assert_eq!(sent.try_recv().unwrap(), GetState {}.to_bytes());
        assert!(sent.try_recv().is_err(), "more than getDifference and getState was asked");
        let s = &d.tracker.state;
        assert_eq!((s.pts, s.seq, d.tracker.refetch), (500, 5, false));
    }

    #[tokio::test]
    async fn too_long_differences_report_the_skipped_range() {
        let too_long = base::updates::Difference::DifferenceTooLong(types::updates::DifferenceTooLong { pts: 50 });
        let empty = base::updates::Difference::DifferenceEmpty(types::updates::DifferenceEmpty { date: 0, seq: 0 });
        let (client, _sent) = Client::scripted_raw(vec![Ok(too_long.to_bytes()), Ok(empty.to_bytes())]);
        let events = client.0.events.record();
        let mut d = Dispatcher::new(client, &types::updates::State { pts: 10, ..state() });
        deliver(&mut d, base::Updates::UpdatesTooLong).await;

        let got: Vec<ClientEvent> = events.try_iter().collect();
        let skipped = ClientEvent::UpdatesSkipped { chat_id: None, from: 10, to: 50, reason: SkipReason::TooLong };
        assert_eq!(format!("{got:?}"), format!("{:?}", [skipped]));
        assert_eq!(d.tracker.state.pts, 50);
    }

    #[tokio::test]
    async fn too_long_channel_differences_report_the_skipped_range() {
        let too_long = types::updates::ChannelDifferenceTooLong {
            topics: None,
            r#final: true,
            timeout: None,
            dialog: dialog(9, 50),
            messages: Vec::new(),
            chats: Vec::new(),
            users: Vec::new(),
        };
        let too_long = base::updates::ChannelDifference::ChannelDifferenceTooLong(Box::new(too_long));
        let (mut d, events) = in_channel(vec![Ok(too_long.to_bytes())], 10);
        d.resolve().await;

        let got: Vec<ClientEvent> = events.try_iter().collect();
        let chat_id = Some(get_channel_id(9));
        let skipped = ClientEvent::UpdatesSkipped { chat_id, from: 10, to: 50, reason: SkipReason::TooLong };
        assert_eq!(format!("{got:?}"), format!("{:?}", [skipped]));
        assert_eq!(d.tracker.state.channels[&9], 50);
    }

    #[tokio::test]
    async fn refused_channel_differences_report_where_they_stopped() {
        let (mut d, events) = in_channel(vec![Err(Error::Rpc(RpcError::parse(400, "CHANNEL_PRIVATE")))], 10);
        d.resolve().await;

        let got: Vec<ClientEvent> = events.try_iter().collect();
        let chat_id = Some(get_channel_id(9));
        let skipped = ClientEvent::UpdatesSkipped { chat_id, from: 10, to: 10, reason: SkipReason::Refused };
        assert!(matches!(got[..], [ClientEvent::DifferenceFailed { .. }, _]), "{got:?}");
        assert_eq!(format!("{:?}", got[1]), format!("{skipped:?}"));
    }

    fn channel_too_long(pts: Option<i32>) -> base::Update {
        let too_long = types::UpdateChannelTooLong {
            channel_id: 9,
            pts,
            last_msg_id: None,
            last_msg_date: None,
            last_message: None,
            read_inbox_max_id: None,
            read_outbox_max_id: None,
        };
        base::Update::UpdateChannelTooLong(Box::new(too_long))
    }

    #[tokio::test]
    async fn a_difference_at_startup_fetches_a_channel_it_names_from_the_pts_given() {
        let difference = types::updates::Difference {
            topics: None,
            new_messages: Vec::new(),
            new_encrypted_messages: Vec::new(),
            other_updates: vec![channel_too_long(Some(5))],
            chats: Vec::new(),
            users: Vec::new(),
            state: base::updates::State::State(Box::new(types::updates::State { pts: 2, ..state() })),
        };
        let difference = base::updates::Difference::Difference(Box::new(difference));
        let page = types::updates::ChannelDifference {
            topics: None,
            r#final: true,
            pts: 7,
            timeout: None,
            new_messages: vec![base::Message::Message(Box::new(Message::bare(42, get_peer(get_channel_id(9)), 0)))],
            other_updates: Vec::new(),
            chats: Vec::new(),
            users: Vec::new(),
        };
        let page = base::updates::ChannelDifference::ChannelDifference(Box::new(page));
        let (client, mut sent) = Client::scripted_raw(vec![Ok(difference.to_bytes()), Ok(page.to_bytes())]);
        let channel = types::InputPeerChannel { channel_id: 9, access_hash: 1 };
        client.0.peers.lock().unwrap().insert(get_channel_id(9), base::InputPeer::InputPeerChannel(Box::new(channel)));
        let seen = raw_updates(&client);
        // The client has never stored a pts for channel 9.
        let mut d = Dispatcher::new(client, &state());
        deliver(&mut d, base::Updates::UpdatesTooLong).await;

        assert!(sent.try_recv().is_ok(), "getDifference was not asked");
        let channel = base::InputChannel::InputChannel(Box::new(types::InputChannel { channel_id: 9, access_hash: 1 }));
        let filter = base::ChannelMessagesFilter::ChannelMessagesFilterEmpty;
        use crate::raw::functions::updates::GetChannelDifference;
        // The offline client is a bot, so it asks for the bot limit.
        let from_5 = GetChannelDifference { force: false, channel, filter, pts: 5, limit: 1_000 };
        assert_eq!(sent.try_recv().unwrap(), from_5.to_bytes());
        assert_eq!((d.tracker.state.channels[&9], seen.lock().unwrap().len()), (7, 1));
    }

    #[tokio::test]
    async fn a_channel_too_long_without_a_pts_for_an_unknown_channel_is_reported() {
        let (client, mut sent) = Client::scripted_raw(Vec::new());
        let events = client.0.events.record();
        let mut d = Dispatcher::new(client, &state());
        let short = types::UpdateShort { update: channel_too_long(None), date: 0 };
        deliver(&mut d, base::Updates::UpdateShort(Box::new(short))).await;

        let got: Vec<ClientEvent> = events.try_iter().collect();
        let chat_id = Some(get_channel_id(9));
        let skipped = ClientEvent::UpdatesSkipped { chat_id, from: 0, to: 0, reason: SkipReason::NoPts };
        assert_eq!(format!("{got:?}"), format!("{:?}", [skipped]));
        assert!(sent.try_recv().is_err(), "a fetch with nowhere to start from was sent");
        assert!(!d.tracker.state.channels.contains_key(&9));
    }

    #[tokio::test]
    async fn the_from_now_window_lets_updates_without_a_pts_through() {
        let client = Client::offline();
        let seen = raw_updates(&client);
        let mut d = Dispatcher::from_now(client, &state(), 10);
        let delete = |pts| {
            let update = types::UpdateDeleteMessages { messages: Vec::new(), pts, pts_count: 1 };
            base::Update::UpdateDeleteMessages(Box::new(update))
        };
        // Neither is dated: one Telegram numbered may have been held from before the run, one it didn't can't be.
        d.tracker.update(delete(2), &Arc::default(), false);
        d.tracker.update(delete(0), &Arc::default(), false);
        d.dispatch_ready();
        settle().await;
        let seen = seen.lock().unwrap();
        let [update] = &seen[..] else { panic!("{seen:?}") };
        assert!(matches!(&update.update, base::Update::UpdateDeleteMessages(u) if u.pts == 0), "{update:?}");
        assert_eq!(d.tracker.state.pts, 2);
    }

    #[tokio::test]
    async fn a_channel_difference_without_catch_up_drops_messages_from_before_the_run() {
        let message = |id, date| base::Message::Message(Box::new(Message::bare(id, get_peer(get_channel_id(9)), date)));
        let page = types::updates::ChannelDifference {
            topics: None,
            r#final: true,
            pts: 5,
            timeout: None,
            new_messages: vec![message(1, 5), message(2, 20)],
            other_updates: Vec::new(),
            chats: Vec::new(),
            users: Vec::new(),
        };
        let page = base::updates::ChannelDifference::ChannelDifference(Box::new(page));
        let (mut d, _events) = in_channel(vec![Ok(page.to_bytes())], 1);
        let seen = raw_updates(&d.client);
        // Named by the first difference of a run that began at 10, and fetched after that window closed.
        d.held_channels.push((9, 10));
        d.resolve().await;
        d.dispatch_ready();
        settle().await;
        assert_eq!((d.recovered.0, seen.lock().unwrap().len(), d.tracker.state.channels[&9]), (1, 1, 5));
    }

    #[tokio::test]
    async fn without_catch_up_a_channel_the_first_difference_names_is_fetched_from_the_run_on() {
        let difference = types::updates::Difference {
            topics: None,
            new_messages: Vec::new(),
            new_encrypted_messages: Vec::new(),
            other_updates: vec![channel_too_long(Some(5))],
            chats: Vec::new(),
            users: Vec::new(),
            state: base::updates::State::State(Box::new(state())),
        };
        let difference = base::updates::Difference::Difference(Box::new(difference));
        let message = |id, date| base::Message::Message(Box::new(Message::bare(id, get_peer(get_channel_id(9)), date)));
        let edit = |id, date| {
            let edited = types::UpdateEditChannelMessage { message: message(id, date), pts: 7, pts_count: 0 };
            base::Update::UpdateEditChannelMessage(Box::new(edited))
        };
        let deleted = types::UpdateDeleteChannelMessages { channel_id: 9, messages: vec![1], pts: 7, pts_count: 1 };
        let page = types::updates::ChannelDifference {
            topics: None,
            r#final: true,
            pts: 7,
            timeout: None,
            new_messages: vec![message(1, 5), message(2, 20)],
            other_updates: vec![edit(3, 5), base::Update::UpdateDeleteChannelMessages(Box::new(deleted)), edit(4, 20)],
            chats: Vec::new(),
            users: Vec::new(),
        };
        let page = base::updates::ChannelDifference::ChannelDifference(Box::new(page));
        let (client, mut sent) = Client::scripted_raw(vec![Ok(difference.to_bytes()), Ok(page.to_bytes())]);
        let channel = types::InputPeerChannel { channel_id: 9, access_hash: 1 };
        client.0.peers.lock().unwrap().insert(get_channel_id(9), base::InputPeer::InputPeerChannel(Box::new(channel)));
        let seen = raw_updates(&client);
        let mut d = Dispatcher::from_now(client, &state(), 10);
        d.resolve().await;
        d.dispatch_ready();
        settle().await;

        assert!(sent.try_recv().is_ok(), "getDifference was not asked");
        assert!(sent.try_recv().is_ok(), "the channel was not fetched");
        let id = |raw: &RawUpdate| {
            let message = match &raw.update {
                base::Update::UpdateNewChannelMessage(u) => &u.message,
                base::Update::UpdateEditChannelMessage(u) => &u.message,
                _ => return None,
            };
            match message {
                base::Message::Message(m) => Some(m.id),
                _ => None,
            }
        };
        let seen = seen.lock().unwrap();
        let ids: Vec<i32> = seen.iter().filter_map(id).collect();
        // The message and the edit from before the run stay dropped, and so does the deletion, which carries no
        // date; later pushes build on the pts the fetch ended at.
        assert_eq!((ids, seen.len()), (vec![2, 4], 2));
        assert_eq!((d.tracker.state.channels.get(&9), d.held_before), (Some(&7), None));
        assert!(d.held_channels.is_empty());
    }

    #[tokio::test]
    async fn a_channel_pts_telegram_calls_invalid_is_forgotten_and_started_again_by_the_next_update() {
        let (mut d, events) = in_channel(vec![refused_pts()], 50);
        let seen = raw_updates(&d.client);
        d.resolve().await;

        let got: Vec<ClientEvent> = events.try_iter().collect();
        let chat_id = Some(get_channel_id(9));
        let skipped = ClientEvent::UpdatesSkipped { chat_id, from: 50, to: 50, reason: SkipReason::Refused };
        assert!(matches!(got[..], [ClientEvent::DifferenceFailed { .. }, _]), "{got:?}");
        assert_eq!(format!("{:?}", got[1]), format!("{skipped:?}"));
        assert!(!d.tracker.state.channels.contains_key(&9));

        // Kept at 50, an update numbered 8 would be taken for one seen; forgotten, it starts the channel again.
        let message = base::Message::Message(Box::new(Message::bare(1, get_peer(get_channel_id(9)), 0)));
        let update = types::UpdateNewChannelMessage { message, pts: 8, pts_count: 1 };
        let short = types::UpdateShort { update: base::Update::UpdateNewChannelMessage(Box::new(update)), date: 0 };
        deliver(&mut d, base::Updates::UpdateShort(Box::new(short))).await;
        assert_eq!((seen.lock().unwrap().len(), d.tracker.state.channels.get(&9)), (1, Some(&8)));
    }

    fn refused_pts() -> crate::errors::Result<Vec<u8>> {
        Err(Error::Rpc(RpcError::parse(400, "PERSISTENT_TIMESTAMP_INVALID")))
    }

    #[tokio::test]
    async fn a_pts_getdifference_calls_invalid_is_replaced_by_the_state_getstate_gives() {
        use crate::raw::functions::updates::{GetDifference, GetState};
        let fresh = types::updates::State { pts: 40, qts: 0, date: 5, seq: 3, unread_count: 0 };
        let fresh = base::updates::State::State(Box::new(fresh));
        let empty = base::updates::Difference::DifferenceEmpty(types::updates::DifferenceEmpty { date: 5, seq: 3 });
        let (client, mut sent) = Client::scripted_raw(vec![refused_pts(), Ok(fresh.to_bytes()), Ok(empty.to_bytes())]);
        let events = client.0.events.record();
        let mut d = Dispatcher::new(client, &types::updates::State { pts: 10, ..state() });
        deliver(&mut d, base::Updates::UpdatesTooLong).await;

        // How many updates came after pts 10 is not known, so the range is empty, as for any refusal.
        let got: Vec<ClientEvent> = events.try_iter().collect();
        let skipped = ClientEvent::UpdatesSkipped { chat_id: None, from: 10, to: 10, reason: SkipReason::Refused };
        assert!(matches!(got[..], [ClientEvent::DifferenceFailed { .. }, _]), "{got:?}");
        assert_eq!(format!("{:?}", got[1]), format!("{skipped:?}"));

        // The next difference starts from the state getState gave, not from the pts Telegram refused.
        deliver(&mut d, base::Updates::UpdatesTooLong).await;
        let difference = |pts, date| {
            GetDifference { pts, pts_limit: None, pts_total_limit: None, date, qts: 0, qts_limit: None }.to_bytes()
        };
        assert_eq!(sent.try_recv().unwrap(), difference(10, 0));
        assert_eq!(sent.try_recv().unwrap(), GetState {}.to_bytes());
        assert_eq!(sent.try_recv().unwrap(), difference(40, 5));
        assert_eq!((d.tracker.state.pts, d.tracker.state.seq), (40, 3));
    }

    fn server_error() -> crate::errors::Result<Vec<u8>> {
        Err(Error::Rpc(RpcError::parse(500, "X")))
    }

    fn short(update: base::Update) -> base::Updates {
        base::Updates::UpdateShort(Box::new(types::UpdateShort { update, date: 0 }))
    }

    fn requests(sent: &mut tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>) -> usize {
        std::iter::from_fn(|| sent.try_recv().ok()).count()
    }

    // Batches keep coming while getState fails: it is asked once a wait, half a second at first, then twice that.
    #[tokio::test(start_paused = true)]
    async fn a_getstate_that_keeps_failing_is_asked_again_only_after_its_wait() {
        use std::time::Duration;
        let (client, mut sent) = Client::scripted_raw(vec![refused_pts(), server_error(), server_error()]);
        let events = client.0.events.record();
        let mut d = Dispatcher::new(client, &types::updates::State { pts: 10, ..state() });
        deliver(&mut d, base::Updates::UpdatesTooLong).await;
        assert_eq!(requests(&mut sent), 2, "getDifference, then getState");

        for _ in 0..3 {
            deliver(&mut d, short(base::Update::UpdateConfig)).await;
        }
        tokio::time::advance(Duration::from_millis(499)).await;
        deliver(&mut d, short(base::Update::UpdateConfig)).await;
        assert_eq!(requests(&mut sent), 0, "asked again within the wait");

        tokio::time::advance(Duration::from_millis(1)).await;
        for _ in 0..3 {
            deliver(&mut d, short(base::Update::UpdateConfig)).await;
        }
        assert_eq!(requests(&mut sent), 1);
        assert!(d.tracker.refetch);
        // The run loop wakes for the next try even with no update coming.
        assert_eq!(d.tracker.deadline(), Some(tokio::time::Instant::now() + Duration::from_secs(1)));
        let failed = events.try_iter().filter(|e| matches!(e, ClientEvent::DifferenceFailed { .. })).count();
        assert_eq!(failed, 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_flood_wait_on_getstate_is_waited_out_and_a_success_ends_the_doubling() {
        use std::time::Duration;
        let flood = Err(Error::Rpc(RpcError::parse(420, "FLOOD_WAIT_30")));
        let fresh = base::updates::State::State(Box::new(types::updates::State { pts: 40, ..state() }));
        let (client, mut sent) = Client::scripted_raw(vec![refused_pts(), flood, Ok(fresh.to_bytes()), server_error()]);
        let mut d = Dispatcher::new(client, &types::updates::State { pts: 10, ..state() });
        deliver(&mut d, base::Updates::UpdatesTooLong).await;
        assert_eq!(requests(&mut sent), 2, "getDifference, then getState");

        // Past the half second a first failure waits, but not past the 30 Telegram asked for.
        tokio::time::advance(Duration::from_secs(29)).await;
        deliver(&mut d, short(base::Update::UpdateConfig)).await;
        assert_eq!(requests(&mut sent), 0, "asked again within the FLOOD_WAIT");
        tokio::time::advance(Duration::from_secs(1)).await;
        deliver(&mut d, short(base::Update::UpdateConfig)).await;
        assert_eq!((requests(&mut sent), d.tracker.state.pts, d.tracker.refetch), (1, 40, false));

        // updatePtsChanged asks at once, and its failure waits half a second again, not the third failure's two.
        deliver(&mut d, short(base::Update::UpdatePtsChanged)).await;
        assert_eq!(requests(&mut sent), 1);
        assert_eq!(d.tracker.deadline(), Some(tokio::time::Instant::now() + Duration::from_millis(500)));
    }

    fn deleted(pts: i32) -> base::Update {
        let update = types::UpdateDeleteMessages { messages: vec![1], pts, pts_count: 1 };
        base::Update::UpdateDeleteMessages(Box::new(update))
    }

    #[tokio::test(start_paused = true)]
    async fn what_a_refused_difference_released_reaches_the_handlers_before_getstate_is_awaited() {
        let (session, _sent) = Session::answering(vec![refused_pts()]);
        let client = Client::with_session(session);
        let seen = raw_updates(&client);
        let mut d = Dispatcher::new(client, &types::updates::State { pts: 10, ..state() });
        // Held, since pts 11 never came; giving up on the difference releases it.
        d.process(Incoming { updates: short(deleted(12)), from_request: false });
        d.tracker.mark(Key::Pts);
        // getState is never answered, and `run` is dropped while it waits.
        let resolve = tokio::time::timeout(std::time::Duration::from_secs(1), d.resolve()).await;
        assert!(resolve.is_err(), "getState was answered");
        settle().await;
        assert!(d.tracker.ready.is_empty());
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn no_difference_is_asked_while_getstate_waits_and_the_one_due_follows_the_state() {
        use std::time::Duration;
        let fresh = base::updates::State::State(Box::new(types::updates::State { pts: 40, ..state() }));
        let empty = base::updates::Difference::DifferenceEmpty(types::updates::DifferenceEmpty { date: 0, seq: 0 });
        let replies = vec![refused_pts(), server_error(), server_error(), Ok(fresh.to_bytes()), Ok(empty.to_bytes())];
        let (client, mut sent) = Client::scripted_raw(replies);
        let mut d = Dispatcher::new(client, &types::updates::State { pts: 10, ..state() });
        deliver(&mut d, base::Updates::UpdatesTooLong).await;
        tokio::time::advance(Duration::from_millis(500)).await;
        deliver(&mut d, short(base::Update::UpdateConfig)).await;
        assert_eq!(requests(&mut sent), 3, "getDifference, then getState twice");

        // Held, since pts 11 never came: the gap expires at 1 s, before getState's next try at 1.5 s.
        deliver(&mut d, short(deleted(12))).await;
        tokio::time::advance(Duration::from_millis(500)).await;
        d.tracker.expire(tokio::time::Instant::now());
        d.resolve().await;
        assert_eq!(requests(&mut sent), 0, "a difference was asked from the refused pts");
        assert_eq!(d.tracker.due, [Key::Pts]);
        // The loop isn't woken again for the gap, only for getState.
        assert_eq!(d.tracker.deadline(), Some(tokio::time::Instant::now() + Duration::from_millis(500)));

        tokio::time::advance(Duration::from_millis(500)).await;
        d.tracker.expire(tokio::time::Instant::now());
        d.resolve().await;
        assert_eq!(requests(&mut sent), 2, "getState, then the difference that was due");
        assert!(d.tracker.due.is_empty());
        assert_eq!(d.tracker.state.pts, 40);
    }

    #[tokio::test]
    async fn without_catch_up_a_channel_the_first_difference_names_without_a_pts_is_not_reported() {
        let difference = types::updates::Difference {
            topics: None,
            new_messages: Vec::new(),
            new_encrypted_messages: Vec::new(),
            other_updates: vec![channel_too_long(None)],
            chats: Vec::new(),
            users: Vec::new(),
            state: base::updates::State::State(Box::new(state())),
        };
        let difference = base::updates::Difference::Difference(Box::new(difference));
        let (client, mut sent) = Client::scripted_raw(vec![Ok(difference.to_bytes())]);
        let events = client.0.events.record();
        let mut d = Dispatcher::from_now(client, &state(), 10);
        d.resolve().await;

        // Skipping what came before the run is what was asked for, as for the common box.
        let got: Vec<ClientEvent> = events.try_iter().collect();
        assert!(got.is_empty(), "{got:?}");
        assert_eq!(requests(&mut sent), 1, "only getDifference");
        assert!(d.held_channels.is_empty() && !d.tracker.state.channels.contains_key(&9));
    }

    #[tokio::test]
    async fn an_update_a_difference_returned_is_not_delivered_again_from_a_held_batch() {
        // It moves pts by 0, so pts can't tell the two copies apart.
        let deleted = || {
            let update = types::UpdateDeleteMessages { messages: vec![1], pts: 1, pts_count: 0 };
            base::Update::UpdateDeleteMessages(Box::new(update))
        };
        let difference = types::updates::Difference {
            topics: None,
            new_messages: Vec::new(),
            new_encrypted_messages: Vec::new(),
            other_updates: vec![deleted()],
            chats: Vec::new(),
            users: Vec::new(),
            state: base::updates::State::State(Box::new(types::updates::State { seq: 3, ..state() })),
        };
        let difference = base::updates::Difference::Difference(Box::new(difference));
        let (client, _sent) = Client::scripted_raw(vec![Ok(difference.to_bytes())]);
        let seen = raw_updates(&client);
        let mut d = Dispatcher::new(client, &state());
        // Held for a seq gap that never fills, carrying a copy of what the difference brings.
        let batch = types::Updates { updates: vec![deleted()], users: Vec::new(), chats: Vec::new(), date: 0, seq: 3 };
        d.process(Incoming { updates: base::Updates::Updates(Box::new(batch)), from_request: false });
        deliver(&mut d, base::Updates::UpdatesTooLong).await;

        assert_eq!((seen.lock().unwrap().len(), d.tracker.state.seq, d.tracker.pending.len()), (1, 3, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn stop_ends_waiting_listeners_before_waiting_for_handlers() {
        let me = vec![base::User::UserEmpty(types::UserEmpty { id: 1 })];
        let empty = base::updates::Difference::DifferenceEmpty(types::updates::DifferenceEmpty { date: 2, seq: 3 });
        let (client, _sent) = Client::scripted_raw(vec![Ok(me.to_bytes()), Ok(empty.to_bytes())]);
        *client.0.state.lock().unwrap() = Some(UpdateState { pts: 1, date: 1, ..Default::default() });
        let (updates, rx) = UpdatesRx::channel();
        *client.0.updates.lock().await = rx;
        let (tx, mut answers) = tokio::sync::mpsc::unbounded_channel();
        let listener = client.clone();
        client.on_message(crate::filters::all(), move |m| {
            let (client, tx) = (listener.clone(), tx.clone());
            async move {
                let _ = tx.send(client.wait_for_message(m.chat.id).await.map(|m| m.id));
                Ok(())
            }
        });
        let start = tokio::time::Instant::now();
        let run = tokio::spawn({
            let client = client.clone();
            async move { client.run().await }
        });
        let batch = types::Updates { updates: vec![new_message(2)], users: vec![], chats: vec![], date: 0, seq: 0 };
        let incoming = Incoming { updates: base::Updates::Updates(Box::new(batch)), from_request: false };
        updates.send(incoming).await.unwrap();
        until_waiting(&client.0.handlers.listeners.messages).await;

        client.stop();
        assert!(run.await.unwrap().is_ok());
        let got = answers.recv().await.expect("the handler never answered");
        assert!(matches!(got, Err(Error::ListenerStopped)), "{got:?}");
        assert!(start.elapsed() < std::time::Duration::from_secs(300), "stop waited for the listener's timeout");
    }

    fn recording_client() -> (Client, Arc<Recording>) {
        recording_client_with(Vec::new())
    }

    fn recording_client_with(replies: Vec<crate::errors::Result<Vec<u8>>>) -> (Client, Arc<Recording>) {
        let engine = Arc::new(Recording::default());
        let (mut client, _sent) = Client::scripted_raw(replies);
        Arc::get_mut(&mut client.0).unwrap().set_store(engine.clone());
        (client, engine)
    }

    /// Runs `d` until the paused clock reaches `at`, then drops the run, so nothing it would do later, such as the
    /// idle getDifference, races what the test checks next.
    async fn run_until(d: &mut Dispatcher, rx: &mut UpdatesRx, at: tokio::time::Instant) {
        tokio::select! {
            _ = d.run(rx) => panic!("the dispatcher stopped"),
            () = tokio::time::sleep_until(at) => {}
        }
    }

    async fn saved_pts(client: &Client, engine: &Recording) -> Option<i32> {
        client.0.store.flush().await;
        engine.load_state().await.unwrap().and_then(|s| s.update).map(|s| s.pts)
    }

    /// Runs a dispatcher over one update that moves pts to 2, then closes the update channel.
    async fn run_until_disconnected(client: &Client, forget_account: bool) -> bool {
        let mut d = Dispatcher::new(client.clone(), &state());
        let (updates, mut rx) = UpdatesRx::channel();
        let short = types::UpdateShort { update: new_message(2), date: 0 };
        let incoming = Incoming { updates: base::Updates::UpdateShort(Box::new(short)), from_request: false };
        updates.send(incoming).await.unwrap();
        drop(updates);
        if forget_account {
            client.forget_account();
        }
        d.run(&mut rx).await
    }

    #[tokio::test]
    async fn a_lost_connection_saves_the_update_state() {
        let (client, engine) = recording_client();
        let stopped = run_until_disconnected(&client, false).await;
        // Read before the client is dropped, which would save it anyway.
        let saved = engine.load_state().await.unwrap().and_then(|s| s.update);
        assert!(!stopped);
        assert_eq!(saved.map(|s| s.pts), Some(2));
    }

    #[tokio::test(start_paused = true)]
    async fn a_moved_state_is_saved_when_no_update_follows() {
        let (client, engine) = recording_client();
        let mut d = Dispatcher::new(client.clone(), &state());
        let (updates, mut rx) = UpdatesRx::channel();
        updates.send(Incoming { updates: short(new_message(2)), from_request: false }).await.unwrap();
        // Nothing comes after it, so only the save's own deadline wakes the loop before the idle one, 15 minutes on:
        // a kill before then would replay the update however long ago it was handled.
        let start = tokio::time::Instant::now();
        run_until(&mut d, &mut rx, start + super::SAVE_EVERY + std::time::Duration::from_secs(1)).await;
        assert_eq!(saved_pts(&client, &engine).await, Some(2));
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_after_a_save_is_saved_by_the_next_one_without_more_updates() {
        let (client, engine) = recording_client();
        let mut d = Dispatcher::new(client.clone(), &state());
        let (updates, mut rx) = UpdatesRx::channel();
        let every = super::SAVE_EVERY;
        let half = std::time::Duration::from_millis(500);
        let start = tokio::time::Instant::now();
        updates.send(Incoming { updates: short(new_message(2)), from_request: false }).await.unwrap();
        run_until(&mut d, &mut rx, start + every + half * 4).await;
        assert_eq!(d.saved.pts, 2, "the first save, at SAVE_EVERY");
        // A burst two seconds after that save, then nothing.
        for pts in 3..=5 {
            updates.send(Incoming { updates: short(new_message(pts)), from_request: false }).await.unwrap();
        }
        run_until(&mut d, &mut rx, start + every * 2 - half).await;
        assert_eq!((d.tracker.state.pts, d.saved.pts), (5, 2), "saved before SAVE_EVERY passed");
        run_until(&mut d, &mut rx, start + every * 2 + half).await;
        assert_eq!((d.saved.pts, saved_pts(&client, &engine).await), (5, Some(5)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_resumed_state_that_never_moves_is_not_written_again() {
        let empty = base::updates::Difference::DifferenceEmpty(types::updates::DifferenceEmpty { date: 1, seq: 0 });
        let (client, engine) = recording_client_with(vec![Ok(empty.to_bytes())]);
        let mut d = Dispatcher::resume(client.clone(), UpdateState { pts: 1, date: 1, ..Default::default() });
        let (_updates, mut rx) = UpdatesRx::channel();
        run_until(&mut d, &mut rx, tokio::time::Instant::now() + super::SAVE_EVERY * 2).await;
        assert_eq!(saved_pts(&client, &engine).await, None);
        assert!(!engine.calls().contains(&"save_state"), "{:?}", engine.calls());
    }

    #[tokio::test(start_paused = true)]
    async fn a_state_a_dropped_run_handed_back_unsaved_is_written() {
        let empty = base::updates::Difference::DifferenceEmpty(types::updates::DifferenceEmpty { date: 0, seq: 0 });
        let (client, engine) = recording_client_with(vec![Ok(empty.to_bytes())]);
        let mut d = Dispatcher::new(client.clone(), &state());
        let (updates, mut rx) = UpdatesRx::channel();
        updates.send(Incoming { updates: short(new_message(2)), from_request: false }).await.unwrap();
        let start = tokio::time::Instant::now();
        // Dropped, as a cancelled `run` drops it, before its first save.
        run_until(&mut d, &mut rx, start + std::time::Duration::from_secs(1)).await;
        drop(d);
        let handed_back = client.0.state.lock().unwrap().take().unwrap();
        assert_eq!(handed_back.pts, 2);
        // The next run resumes from it and nothing moves it again.
        let mut d = Dispatcher::resume(client.clone(), handed_back);
        run_until(&mut d, &mut rx, start + super::SAVE_EVERY * 2).await;
        assert_eq!(saved_pts(&client, &engine).await, Some(2));
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_waiting_room_does_not_hold_the_save_up() {
        let (client, engine) = recording_client();
        let mut d = Dispatcher::new(client.clone(), &state());
        // A handler cap with no free slot: every handler waits, and the waiting room fills.
        d.handling.tasks = super::tasks::Tasks::new(false, Some(Arc::new(tokio::sync::Semaphore::new(0))));
        for _ in 0..super::tasks::MAX_WAITING_HANDLERS {
            d.handling.tasks.raw(Box::pin(async { Ok::<(), Error>(()) }));
        }
        assert!(d.handling.tasks.full());
        d.tracker.state.pts = 2;
        let (_updates, mut rx) = UpdatesRx::channel();
        let start = tokio::time::Instant::now();
        run_until(&mut d, &mut rx, start + super::SAVE_EVERY + std::time::Duration::from_secs(1)).await;
        assert_eq!(saved_pts(&client, &engine).await, Some(2));
    }

    #[tokio::test]
    async fn a_lost_connection_saves_nothing_for_a_forgotten_account() {
        let (client, engine) = recording_client();
        let stopped = run_until_disconnected(&client, true).await;
        assert!(!stopped);
        assert!(!engine.calls().contains(&"save_state"), "{:?}", engine.calls());
    }

    #[tokio::test]
    async fn stop_saves_the_state_from_before_a_held_seq_batch() {
        let (client, engine) = recording_client();
        let before = types::updates::State { pts: 1, qts: 0, date: 5, seq: 1, unread_count: 0 };
        let mut d = Dispatcher::new(client.clone(), &before);
        let (updates, mut rx) = UpdatesRx::channel();
        let in_channel = types::UpdateDeleteChannelMessages { channel_id: 9, messages: vec![1], pts: 4, pts_count: 1 };
        let in_channel = base::Update::UpdateDeleteChannelMessages(Box::new(in_channel));
        // Held for seq 2, which never comes, with a pts, a channel's pts and a date it would have moved.
        let batch =
            types::Updates { updates: vec![new_message(2), in_channel], users: vec![], chats: vec![], date: 9, seq: 3 };
        updates.send(Incoming { updates: base::Updates::Updates(Box::new(batch)), from_request: false }).await.unwrap();
        // Held in turn, behind the pts the batch holds.
        updates.send(Incoming { updates: short(new_message(3)), from_request: false }).await.unwrap();
        let (stopped, ()) = tokio::join!(d.run(&mut rx), async {
            settle().await;
            client.stop();
        });

        let saved = engine.load_state().await.unwrap().and_then(|s| s.update);
        assert!(stopped);
        assert_eq!(d.tracker.pending.len(), 2);
        assert_eq!(saved, Some(UpdateState { pts: 1, date: 5, seq: 1, ..Default::default() }));
    }

    #[tokio::test]
    async fn a_refused_difference_after_the_qts_cap_reports_once_and_leaves_qts_to_fetch() {
        let (client, _sent) = Client::scripted_raw(vec![Err(Error::Rpc(RpcError::parse(400, "X")))]);
        let events = client.0.events.record();
        let mut d = Dispatcher::new(client, &types::updates::State { qts: 5, ..state() });
        let stopped = |qts| {
            let update = types::UpdateBotStopped { user_id: 1, date: 0, stopped: true, qts };
            short(base::Update::UpdateBotStopped(Box::new(update)))
        };
        // qts 6 never comes: one past the cap, the held ones are dropped and the account's difference is asked for.
        for qts in 7..=7 + super::tracker::MAX_PENDING as i32 {
            d.process(Incoming { updates: stopped(qts), from_request: false });
        }
        assert_eq!((d.tracker.pending.len(), d.tracker.due.clone()), (0, vec![Key::Pts]));
        d.resolve().await;

        let got: Vec<ClientEvent> = events.try_iter().collect();
        let skipped = ClientEvent::UpdatesSkipped { chat_id: None, from: 1, to: 1, reason: SkipReason::Refused };
        assert!(matches!(got[..], [ClientEvent::DifferenceFailed { .. }, _]), "{got:?}");
        assert_eq!(format!("{:?}", got[1]), format!("{skipped:?}"));
        // Not moved past the dropped ones, so the next difference, in this run or the next, brings them, and one is
        // asked for again.
        assert_eq!(d.tracker.state.qts, 5);
        assert!(d.tracker.retries.iter().any(|&(_, key)| key == Key::Qts), "{:?}", d.tracker.retries);
    }

    /// A too-long answer for channel 9 that carries a dialogFolder, so no pts.
    fn too_long_in_a_folder(messages: Vec<base::Message>) -> Vec<u8> {
        let folder = types::DialogFolder {
            pinned: false,
            folder: base::Folder::Folder(Box::new(types::Folder {
                autofill_new_broadcasts: false,
                autofill_public_groups: false,
                autofill_new_correspondents: false,
                id: 1,
                title: "Archive".into(),
                photo: None,
            })),
            peer: get_peer(get_channel_id(9)),
            top_message: 3,
            unread_muted_peers_count: 0,
            unread_unmuted_peers_count: 0,
            unread_muted_messages_count: 0,
            unread_unmuted_messages_count: 0,
        };
        let too_long = types::updates::ChannelDifferenceTooLong {
            topics: None,
            r#final: true,
            timeout: None,
            dialog: base::Dialog::DialogFolder(Box::new(folder)),
            messages,
            chats: Vec::new(),
            users: Vec::new(),
        };
        base::updates::ChannelDifference::ChannelDifferenceTooLong(Box::new(too_long)).to_bytes()
    }

    fn deleted_in_channel(pts: i32) -> base::Updates {
        let update = types::UpdateDeleteChannelMessages { channel_id: 9, messages: vec![1], pts, pts_count: 1 };
        short(base::Update::UpdateDeleteChannelMessages(Box::new(update)))
    }

    #[tokio::test]
    async fn a_too_long_channel_difference_without_a_dialog_pts_forgets_the_channel() {
        let message = base::Message::Message(Box::new(Message::bare(42, get_peer(get_channel_id(9)), 0)));
        let (mut d, events) = in_channel(vec![Ok(too_long_in_a_folder(vec![message]))], 10);
        let seen = raw_updates(&d.client);
        // Held for the gap the fetch is for.
        deliver(&mut d, deleted_in_channel(13)).await;

        let got: Vec<ClientEvent> = events.try_iter().collect();
        let chat_id = Some(get_channel_id(9));
        let skipped = ClientEvent::UpdatesSkipped { chat_id, from: 10, to: 10, reason: SkipReason::TooLong };
        assert_eq!(format!("{got:?}"), format!("{:?}", [skipped]));
        let delivered: Vec<u32> = seen.lock().unwrap().iter().map(RawUpdate::constructor_id).collect();
        assert_eq!(delivered, [types::UpdateNewChannelMessage::CONSTRUCTOR_ID]);
        let s = &d.tracker;
        assert_eq!((s.state.channels.get(&9), s.pending.len(), s.due.len()), (None, 0, 0));
        // The next update pushed for it starts it again instead of waiting on the old pts.
        deliver(&mut d, deleted_in_channel(15)).await;
        assert_eq!((d.tracker.state.channels.get(&9), d.tracker.pending.len()), (Some(&15), 0));
    }

    #[tokio::test]
    async fn a_channel_named_before_the_run_reports_the_held_updates_its_forgetting_drops() {
        let (mut d, events) = in_channel(vec![Ok(too_long_in_a_folder(Vec::new()))], 10);
        let seen = raw_updates(&d.client);
        // Named by the first difference of a run without catch-up, so what came before the run isn't reported.
        d.held_channels.push((9, 10));
        // Pushed during the run and held for the gap the fetch is for.
        deliver(&mut d, deleted_in_channel(13)).await;

        let got: Vec<ClientEvent> = events.try_iter().collect();
        let chat_id = Some(get_channel_id(9));
        let skipped = ClientEvent::UpdatesSkipped { chat_id, from: 10, to: 10, reason: SkipReason::TooLong };
        assert_eq!(format!("{got:?}"), format!("{:?}", [skipped]));
        assert!(seen.lock().unwrap().is_empty());
        let s = &d.tracker;
        assert_eq!((s.state.channels.get(&9), s.pending.len(), s.due.len()), (None, 0, 0));
    }

    #[tokio::test]
    async fn a_channel_named_before_the_run_is_forgotten_quietly_when_nothing_is_held() {
        let (mut d, events) = in_channel(vec![Ok(too_long_in_a_folder(Vec::new()))], 10);
        d.held_channels.push((9, 10));
        d.resolve().await;

        assert_eq!(events.try_iter().count(), 0);
        let s = &d.tracker;
        assert_eq!((s.state.channels.get(&9), s.pending.len(), s.due.len()), (None, 0, 0));
    }

    fn with_seq(updates: Vec<base::Update>, seq: i32) -> base::Updates {
        base::Updates::Updates(Box::new(types::Updates { updates, users: vec![], chats: vec![], date: 0, seq }))
    }

    #[tokio::test]
    async fn a_forgotten_channel_drops_its_updates_from_the_batches_held_for_seq() {
        let message = || base::Message::Message(Box::new(Message::bare(42, get_peer(get_channel_id(9)), 0)));
        let (mut d, _events) = in_channel(vec![Ok(too_long_in_a_folder(vec![message()]))], 10);
        let seen = raw_updates(&d.client);
        // Held for seq 1, which hasn't come: the channel's message 42, which the too-long answer brings too.
        let update = types::UpdateNewChannelMessage { message: message(), pts: 11, pts_count: 1 };
        deliver(&mut d, with_seq(vec![base::Update::UpdateNewChannelMessage(Box::new(update))], 2)).await;
        // Seq 1 comes, and the held batch goes out without the message the answer delivered.
        deliver(&mut d, with_seq(Vec::new(), 1)).await;

        let delivered: Vec<u32> = seen.lock().unwrap().iter().map(RawUpdate::constructor_id).collect();
        assert_eq!(delivered, [types::UpdateNewChannelMessage::CONSTRUCTOR_ID]);
        let s = &d.tracker;
        assert_eq!((s.state.seq, s.state.channels.get(&9), s.pending.len()), (2, None, 0));
    }

    #[tokio::test]
    async fn a_run_dropped_between_difference_pages_has_handled_what_it_hands_back() {
        let state = types::updates::State { pts: 50, qts: 0, date: 5, seq: 0, unread_count: 0 };
        let slice = types::updates::DifferenceSlice {
            topics: None,
            new_messages: vec![base::Message::Message(Box::new(Message::bare(42, get_peer(7), 0)))],
            new_encrypted_messages: Vec::new(),
            other_updates: Vec::new(),
            chats: Vec::new(),
            users: Vec::new(),
            intermediate_state: base::updates::State::State(Box::new(state)),
        };
        let page = base::updates::Difference::DifferenceSlice(Box::new(slice));
        // The first page is answered, the second never is.
        let (session, mut sent) = Session::answering(vec![Ok(page.to_bytes())]);
        let client = Client::with_session(session);
        let seen = raw_updates(&client);
        let (_updates, mut rx) = UpdatesRx::channel_with(client.0.events.clone());
        let mut d = Dispatcher::resume(client.clone(), UpdateState { pts: 10, date: 1, ..Default::default() });
        tokio::select! {
            _ = d.run(&mut rx) => panic!("run ended"),
            _ = async { sent.recv().await; sent.recv().await } => {}
        }
        drop(d);
        settle().await;
        let handed_back = client.0.state.lock().unwrap().as_ref().map(|s| s.pts);
        assert_eq!((handed_back, seen.lock().unwrap().len()), (Some(50), 1));
    }

    /// A page of getDifference with message `id` in it, which leaves the state at `pts`.
    fn page(id: i32, pts: i32, last: bool) -> crate::errors::Result<Vec<u8>> {
        let state = types::updates::State { pts, qts: 0, date: 5, seq: 0, unread_count: 0 };
        let state = base::updates::State::State(Box::new(state));
        let new_messages = vec![base::Message::Message(Box::new(Message::bare(id, get_peer(7), 0)))];
        let (new_encrypted_messages, other_updates, chats, users) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        Ok(if last {
            let page = types::updates::Difference {
                topics: None,
                new_messages,
                new_encrypted_messages,
                other_updates,
                chats,
                users,
                state,
            };
            base::updates::Difference::Difference(Box::new(page)).to_bytes()
        } else {
            let page = types::updates::DifferenceSlice {
                topics: None,
                new_messages,
                new_encrypted_messages,
                other_updates,
                chats,
                users,
                intermediate_state: state,
            };
            base::updates::Difference::DifferenceSlice(Box::new(page)).to_bytes()
        })
    }

    const LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

    /// Long enough for every handler of a full waiting room to be polled, and for what they lead to.
    async fn settle_room() {
        for _ in 0..500 {
            tokio::task::yield_now().await;
        }
    }

    type Bodies = tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>;

    /// A client that missed two pages of one message each, and its dispatcher, whose handlers' waiting room the first
    /// page fills: the handlers before it end once the gate has a permit.
    fn behind_a_full_room() -> (Client, Dispatcher, Arc<tokio::sync::Semaphore>, Bodies) {
        behind_a_full_room_with(vec![page(42, 50, false), page(43, 60, true)])
    }

    fn behind_a_full_room_with(
        answers: Vec<crate::errors::Result<Vec<u8>>>,
    ) -> (Client, Dispatcher, Arc<tokio::sync::Semaphore>, Bodies) {
        let (session, sent) = Session::answering(answers);
        let mut client = Client::with_session(session);
        Arc::get_mut(&mut client.0).unwrap().handler_permits = Some(Arc::new(tokio::sync::Semaphore::new(1)));
        let mut d = Dispatcher::resume(client.clone(), UpdateState { pts: 10, date: 1, ..Default::default() });
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        for _ in 0..super::tasks::MAX_WAITING_HANDLERS {
            let gate = gate.clone();
            d.handling.tasks.raw(Box::pin(async move {
                drop(gate.acquire().await);
                Ok(())
            }));
        }
        assert!(!d.handling.tasks.full());
        (client, d, gate, sent)
    }

    #[tokio::test]
    async fn catching_up_waits_for_the_handlers_waiting_room() {
        let (client, mut d, gate, mut sent) = behind_a_full_room();
        let seen = raw_updates(&client);
        let (_updates, mut rx) = UpdatesRx::channel_with(client.0.events.clone());
        let caught_up = async {
            sent.recv().await;
            settle_room().await;
            assert!(sent.try_recv().is_err(), "the second page was asked for with the waiting room full");
            gate.add_permits(1);
            sent.recv().await;
            while seen.lock().unwrap().len() < 2 {
                tokio::task::yield_now().await;
            }
        };
        tokio::select! {
            _ = d.run(&mut rx) => panic!("run ended"),
            caught_up = tokio::time::timeout(LIMIT, caught_up) => assert!(caught_up.is_ok(), "never caught up"),
        }
        assert_eq!(d.tracker.state.pts, 60);
    }

    // The gate never opens: only `recover_gaps` answering can free the slot its caller would hold.
    #[tokio::test]
    async fn recover_gaps_is_answered_with_the_waiting_room_full() {
        let (client, mut d, _gate, mut sent) = behind_a_full_room();
        let _seen = raw_updates(&client);
        let (_updates, mut rx) = UpdatesRx::channel_with(client.0.events.clone());
        let recovered = async {
            sent.recv().await;
            settle_room().await;
            assert!(sent.try_recv().is_err(), "the second page was asked for with the waiting room full");
            client.recover_gaps().await
        };
        let recovered = tokio::select! {
            _ = d.run(&mut rx) => panic!("run ended"),
            recovered = tokio::time::timeout(LIMIT, recovered) => recovered.expect("the caller waits for ever"),
        };
        assert!(matches!(recovered, Ok((1, 0))), "{recovered:?}");
    }

    #[tokio::test]
    async fn stop_ends_the_wait_for_missed_updates() {
        // The first page is answered, the second never is.
        let (session, mut sent) = Session::answering(vec![page(42, 50, false)]);
        let mut client = Client::with_session(session);
        let engine = Arc::new(Recording::default());
        Arc::get_mut(&mut client.0).unwrap().set_store(engine.clone());
        let seen = raw_updates(&client);
        let (_updates, mut rx) = UpdatesRx::channel_with(client.0.events.clone());
        let mut d = Dispatcher::resume(client.clone(), UpdateState { pts: 10, date: 1, ..Default::default() });
        let stopping = async {
            sent.recv().await;
            sent.recv().await;
            client.stop();
        };
        let (stopped, ()) = tokio::join!(tokio::time::timeout(LIMIT, d.run(&mut rx)), stopping);
        assert!(matches!(stopped, Ok(true)), "stop waited for the answer: {stopped:?}");
        assert_eq!((saved_pts(&client, &engine).await, seen.lock().unwrap().len()), (Some(50), 1));
    }

    /// The last getDifference page, which brings one message and names channels 9 and 10 as too long, at pts 5.
    fn page_naming_channels() -> crate::errors::Result<Vec<u8>> {
        let too_long = |id| {
            let mut update = channel_too_long(Some(5));
            if let base::Update::UpdateChannelTooLong(u) = &mut update {
                u.channel_id = id;
            }
            update
        };
        let page = types::updates::Difference {
            topics: None,
            new_messages: vec![base::Message::Message(Box::new(Message::bare(42, get_peer(7), 0)))],
            new_encrypted_messages: Vec::new(),
            other_updates: vec![too_long(9), too_long(10)],
            chats: Vec::new(),
            users: Vec::new(),
            state: base::updates::State::State(Box::new(types::updates::State { pts: 50, date: 5, ..state() })),
        };
        Ok(base::updates::Difference::Difference(Box::new(page)).to_bytes())
    }

    fn channel_page(channel: i64, pts: i32, last: bool) -> crate::errors::Result<Vec<u8>> {
        let message = Message::bare(pts, get_peer(get_channel_id(channel)), 0);
        let page = types::updates::ChannelDifference {
            topics: None,
            r#final: last,
            pts,
            timeout: None,
            new_messages: vec![base::Message::Message(Box::new(message))],
            other_updates: Vec::new(),
            chats: Vec::new(),
            users: Vec::new(),
        };
        Ok(base::updates::ChannelDifference::ChannelDifference(Box::new(page)).to_bytes())
    }

    fn know_channels(client: &Client) {
        for channel_id in [9, 10] {
            let peer = types::InputPeerChannel { channel_id, access_hash: 1 };
            let peer = base::InputPeer::InputPeerChannel(Box::new(peer));
            client.0.peers.lock().unwrap().insert(get_channel_id(channel_id), peer);
        }
    }

    // The state saved is past the difference that named the channels, so the next run wouldn't hear of them.
    #[tokio::test]
    async fn stop_first_fetches_the_channels_the_difference_named() {
        let stopping = Arc::new(std::sync::OnceLock::<Client>::new());
        let stop = stopping.clone();
        // The first answer about channel 10 comes with the stop and is dropped, so it is asked about again.
        let answers = [
            page_naming_channels(),
            channel_page(10, 6, false),
            channel_page(10, 6, false),
            channel_page(10, 7, true),
            channel_page(9, 8, true),
        ];
        let mut answers = answers.into_iter().enumerate();
        let session = Session::responding(Default::default(), move |_, _, _| {
            let (i, answer) = answers.next().expect("asked too often");
            if i == 1 {
                stop.get().unwrap().stop();
            }
            answer
        });
        let client = Client::with_session(session);
        assert!(stopping.set(client.clone()).is_ok());
        know_channels(&client);
        let seen = raw_updates(&client);
        let (_updates, mut rx) = UpdatesRx::channel_with(client.0.events.clone());
        let mut d = Dispatcher::resume(client.clone(), UpdateState { pts: 10, date: 1, ..Default::default() });
        assert!(matches!(tokio::time::timeout(LIMIT, d.run(&mut rx)).await, Ok(true)));
        assert_eq!((d.tracker.state.channels[&9], d.tracker.state.channels[&10]), (8, 7));
        assert_eq!(seen.lock().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn stop_with_the_waiting_room_full_still_fetches_the_channels() {
        let answers = vec![page_naming_channels(), channel_page(10, 7, true), channel_page(9, 8, true)];
        let (client, mut d, gate, mut sent) = behind_a_full_room_with(answers);
        know_channels(&client);
        let seen = raw_updates(&client);
        let (_updates, mut rx) = UpdatesRx::channel_with(client.0.events.clone());
        let stopping = async {
            sent.recv().await;
            settle_room().await;
            assert!(sent.try_recv().is_err(), "a channel was asked about with the waiting room full");
            client.stop();
            settle_room().await;
            assert!(sent.try_recv().is_err(), "a channel was asked about with the waiting room full");
            gate.add_permits(1);
        };
        let (stopped, ()) = tokio::join!(tokio::time::timeout(LIMIT, d.run(&mut rx)), stopping);
        assert!(matches!(stopped, Ok(true)), "{stopped:?}");
        assert_eq!((d.tracker.state.channels[&9], d.tracker.state.channels[&10]), (8, 7));
        assert_eq!(seen.lock().unwrap().len(), 3);
    }

    // No timeout around `run`: the store thread answers outside the runtime, and the paused clock would jump to it.
    #[tokio::test(start_paused = true)]
    async fn stop_gives_up_on_channels_telegram_does_not_answer_about() {
        for (timeout, waited) in [(None, 5), (Some(1), 1)] {
            let (session, mut sent) = Session::answering(vec![page_naming_channels()]);
            let client = Client::with_session(session);
            know_channels(&client);
            let events = client.0.events.record();
            let (_updates, mut rx) = UpdatesRx::channel_with(client.0.events.clone());
            let mut d = Dispatcher::resume(client.clone(), UpdateState { pts: 10, date: 1, ..Default::default() });
            let start = tokio::time::Instant::now();
            let stopping = async {
                sent.recv().await;
                sent.recv().await;
                match timeout {
                    Some(secs) => client.stop_with_timeout(std::time::Duration::from_secs(secs)),
                    None => client.stop(),
                }
            };
            let (stopped, ()) = tokio::join!(d.run(&mut rx), stopping);
            assert!(stopped && start.elapsed().as_secs() >= waited);
            assert!(sent.try_recv().is_ok(), "the channel cut by the stop wasn't asked about again");
            assert!(sent.try_recv().is_err(), "another channel was asked about");
            let got: Vec<ClientEvent> = events.try_iter().collect();
            let error = Arc::new(Error::Timeout);
            let gave_up = |id| {
                let (chat_id, reason) = (Some(get_channel_id(id)), SkipReason::GaveUp);
                ClientEvent::UpdatesSkipped { chat_id, from: 5, to: 5, reason }
            };
            let expected = [ClientEvent::DifferenceFailed { error }, gave_up(9), gave_up(10)];
            assert_eq!(format!("{got:?}"), format!("{expected:?}"));
        }
    }

    // Nothing runs the retries once `run` ends.
    #[tokio::test]
    async fn stop_reports_the_channels_waiting_for_a_retry() {
        let stopping = Arc::new(std::sync::OnceLock::<Client>::new());
        let stop = stopping.clone();
        let mut asked = 0;
        let session = Session::responding(Default::default(), move |_, _, _| {
            asked += 1;
            match asked {
                1 => page_naming_channels(),
                // Channel 10, and then 9: once cut by the stop, and once after it.
                2 => Err(Error::Disconnected),
                _ => {
                    stop.get().unwrap().stop();
                    Err(Error::Disconnected)
                }
            }
        });
        let client = Client::with_session(session);
        assert!(stopping.set(client.clone()).is_ok());
        know_channels(&client);
        let events = client.0.events.record();
        let (_updates, mut rx) = UpdatesRx::channel_with(client.0.events.clone());
        let mut d = Dispatcher::resume(client.clone(), UpdateState { pts: 10, date: 1, ..Default::default() });
        assert!(matches!(tokio::time::timeout(LIMIT, d.run(&mut rx)).await, Ok(true)));
        let skipped = |event| match event {
            ClientEvent::UpdatesSkipped { chat_id, .. } => chat_id,
            _ => None,
        };
        let skipped: Vec<i64> = events.try_iter().filter_map(skipped).collect();
        assert_eq!(skipped, [get_channel_id(10), get_channel_id(9)]);
    }

    #[tokio::test]
    async fn a_cut_recover_gaps_leaves_only_the_channels_known_to_have_missed_updates() {
        let account_too = Some(vec![get_channel_id(10), 0]);
        // Channel 9 is due before the call or not, getState is waited for or not, and this many answers come: about
        // channel 10, and then the account's, which names both channels.
        let cases = [
            (None, true, false, 0, vec![9]),
            (None, true, false, 1, vec![9]),
            (None, true, false, 2, vec![9, 10]),
            (None, true, true, 1, vec![9]),
            (account_too.clone(), false, false, 0, vec![]),
            (account_too.clone(), false, false, 1, vec![]),
            (account_too, false, false, 2, vec![9, 10]),
        ];
        for (i, (chats, due, refetch, answered, expected)) in cases.into_iter().enumerate() {
            let mut answers = vec![channel_page(10, 6, true), page_naming_channels()];
            answers.truncate(answered);
            let (session, mut sent) = Session::answering(answers);
            let client = Client::with_session(session);
            know_channels(&client);
            let mut d = Dispatcher::resume(client.clone(), UpdateState { pts: 10, date: 1, ..Default::default() });
            d.tracker.due.clear();
            d.tracker.state.channels.insert(10, 5);
            if due {
                d.tracker.due.push(Key::Channel(9));
                d.tracker.state.channels.insert(9, 5);
            }
            if refetch {
                d.tracker.refetch = true;
                d.tracker.refetch_after = Some(tokio::time::Instant::now() + LIMIT);
            }
            let (reply, _recovered) = tokio::sync::oneshot::channel();
            let unanswered = async {
                for _ in 0..=answered {
                    sent.recv().await;
                }
            };
            tokio::select! {
                biased;
                () = d.recover(super::Recover { chats, reply }) => panic!("case {i} got every answer"),
                () = unanswered => {}
            }
            let mut missed = d.missed_channels();
            missed.sort_unstable();
            assert_eq!(missed, expected, "case {i}");
        }
    }

    #[tokio::test]
    async fn stop_ends_a_recover_gaps_that_gets_no_answer() {
        let (session, mut sent) = Session::answering(Vec::new());
        let client = Client::with_session(session);
        know_channels(&client);
        let (_updates, mut rx) = UpdatesRx::channel_with(client.0.events.clone());
        let mut d = Dispatcher::new(client.clone(), &state());
        // Asked about like every known channel, with nothing known to be missed there: `stop` leaves them.
        d.tracker.state.channels.extend([(9, 5), (10, 5)]);
        let recovering = async {
            // `run` takes requests from its first poll on.
            tokio::task::yield_now().await;
            let stopping = async {
                sent.recv().await;
                client.stop();
            };
            tokio::join!(async { client.recover_gaps().await }, stopping).0
        };
        let (stopped, recovered) = tokio::join!(tokio::time::timeout(LIMIT, d.run(&mut rx)), recovering);
        assert!(matches!(stopped, Ok(true)), "stop waited for the answer: {stopped:?}");
        assert!(matches!(recovered, Err(Error::Disconnected)), "{recovered:?}");
        assert!(sent.try_recv().is_err(), "a channel was asked about after the stop");
    }

    #[tokio::test]
    async fn a_message_a_dropped_listener_took_still_reaches_the_handlers() {
        use crate::dispatcher::listeners::tests::new_message;
        let client = Client::offline();
        let handled = Arc::new(Mutex::new(Vec::new()));
        let log = handled.clone();
        client.on_message(crate::filters::all(), move |m| {
            log.lock().unwrap().push(m.id);
            async { Ok(()) }
        });
        let mut d = Dispatcher::new(client.clone(), &state());
        let mut listen = std::future::IntoFuture::into_future(client.listen::<Message>());
        tokio::select! {
            biased;
            _ = &mut listen => panic!("nothing was offered"),
            () = std::future::ready(()) => {}
        }
        // The listener takes the message, then is dropped before it reads it, as a `select!` that picks another
        // branch does.
        d.dispatch(new_message(5, 7), &Arc::default());
        drop(listen);
        let (_updates, mut rx) = UpdatesRx::channel_with(client.0.events.clone());
        let reached = async {
            while handled.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        };
        tokio::select! {
            _ = d.run(&mut rx) => panic!("run ended"),
            _ = tokio::time::timeout(std::time::Duration::from_secs(5), reached) => {}
        }
        assert_eq!(*handled.lock().unwrap(), [5]);
    }

    #[tokio::test(start_paused = true)]
    async fn with_a_handler_cap_updates_wait_in_the_queue_once_the_waiting_room_is_full() {
        use super::tasks::MAX_WAITING_HANDLERS;
        let mut client = Client::offline();
        Arc::get_mut(&mut client.0).unwrap().handler_permits = Some(Arc::new(tokio::sync::Semaphore::new(1)));
        // The first handler never ends, so every later one waits for its slot.
        client.on_raw_update(|_, _| std::future::pending::<crate::errors::Result<()>>());
        let mut d = Dispatcher::new(client.clone(), &state());
        let (updates, mut rx) = UpdatesRx::channel_with(client.0.events.clone());
        let status = || {
            let status = types::UpdateUserStatus { user_id: 7, status: base::UserStatus::UserStatusEmpty };
            let update = types::UpdateShort { update: base::Update::UpdateUserStatus(Box::new(status)), date: 0 };
            Incoming { updates: base::Updates::UpdateShort(Box::new(update)), from_request: false }
        };
        let offered = 3 * MAX_WAITING_HANDLERS;
        let feed = async {
            let mut taken = 0;
            while taken < offered {
                let send = tokio::time::timeout(std::time::Duration::from_secs(1), updates.send(status()));
                if send.await.is_err() {
                    break;
                }
                taken += 1;
            }
            taken
        };
        let taken = tokio::select! {
            _ = d.run(&mut rx) => panic!("run ended"),
            taken = feed => taken,
        };
        // One running, the waiting room, and what the update queue holds (8 in tests).
        let room = MAX_WAITING_HANDLERS..=1 + MAX_WAITING_HANDLERS + 8 + 1;
        assert!(room.contains(&taken), "the dispatcher took {taken} of {offered} updates");
    }

    // Real time: the store thread answers outside the runtime, which a paused clock would race past.
    #[tokio::test]
    async fn stop_with_timeout_cancels_the_handlers_left_and_reports_each() {
        let client = Client::offline();
        let events = client.0.events.record();
        // The handler never ends, so only the deadline lets `run` return.
        client.on_raw_update(|_, _| std::future::pending::<crate::errors::Result<()>>());
        let mut d = Dispatcher::new(client.clone(), &state());
        let (updates, mut rx) = UpdatesRx::channel_with(client.0.events.clone());
        updates.send(Incoming { updates: short(new_message(2)), from_request: false }).await.unwrap();
        let run = tokio::time::timeout(std::time::Duration::from_secs(10), d.run(&mut rx));
        let (stopped, ()) = tokio::join!(run, async {
            settle().await;
            client.stop();
            settle().await;
            // Called after `stop`, it bounds the wait already begun.
            client.stop_with_timeout(std::time::Duration::from_millis(50));
        });

        assert!(matches!(stopped, Ok(true)), "{stopped:?}");
        let got: Vec<ClientEvent> = events.try_iter().collect();
        let [ClientEvent::HandlerFailed { error }] = &got[..] else { panic!("{got:?}") };
        assert_eq!(error.kind, crate::handlers::UpdateKind::Raw);
        assert!(matches!(error.error, Error::Timeout), "{got:?}");
    }
}
