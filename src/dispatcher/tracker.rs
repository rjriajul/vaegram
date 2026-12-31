use std::cmp::Ordering;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use super::Entities;
use crate::enums::SkipReason;
use crate::errors::{Error, Result};
use crate::raw::{base, types};
use crate::storage::UpdateState;

// https://core.telegram.org/api/updates#recovering-gaps
const GAP_TIMEOUT: Duration = Duration::from_millis(500);
// The same page tells clients to call getDifference after 15 minutes without updates, in case the server
// stopped pushing.
const IDLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const MAX_RETRIES: u32 = 5;
// Past this many held updates for one key the client is too far behind to fill the hole from what it holds, and the
// cap keeps a key that never fills from growing without bound. Held pts, qts and channel updates are dropped, since
// getDifference refetches them; held seq batches are released instead, since they also carry updates getDifference
// may not bring back: channel updates, which it returns only when it chooses to, and updates that move no counter.
pub(super) const MAX_PENDING: usize = 1024;

/// The channel whose box `update` belongs to; `None` for the account's own.
pub(super) fn channel_of(update: &base::Update) -> Option<i64> {
    fn chat(message: &base::Message) -> Option<&base::Peer> {
        match message {
            base::Message::Message(m) => Some(&m.peer_id),
            base::Message::MessageService(m) => Some(&m.peer_id),
            base::Message::MessageEmpty(m) => m.peer_id.as_ref(),
        }
    }
    let peer = match update {
        base::Update::UpdateNewChannelMessage(u) => chat(&u.message)?,
        base::Update::UpdateEditChannelMessage(u) => chat(&u.message)?,
        // One constructor for every chat, numbered by the box its chat is in:
        // https://github.com/TelegramMessenger/widget-sandbox/blob/main/docs/tgw-format.md
        base::Update::UpdateMessageWidgetData(u) => &u.peer,
        base::Update::UpdateDeleteChannelMessages(u) => return Some(u.channel_id),
        base::Update::UpdateChannelWebPage(u) => return Some(u.channel_id),
        base::Update::UpdatePinnedChannelMessages(u) => return Some(u.channel_id),
        // One constructor for every kind of chat: a channel's pts numbers it there, the common box's elsewhere.
        base::Update::UpdateDeleteMessagesUpTo(u) => {
            return match &u.peer {
                base::Peer::PeerChannel(p) => Some(p.channel_id),
                _ => None,
            };
        }
        _ => return None,
    };
    match peer {
        base::Peer::PeerChannel(p) => Some(p.channel_id),
        _ => None,
    }
}

/// The counter `update` moves, with its value before and after the update, or `None` when no counter numbers it;
/// `channel` is [`channel_of`] the update, and whether it is numbered doesn't depend on it. A pts or qts of 0 numbers
/// nothing: Telegram sends it on updates it doesn't order, which clients apply in any order. Checked against a
/// counter, it would always pass for one already seen.
pub(super) fn counter_of(update: &base::Update, channel: Option<i64>) -> Option<(Key, i32, i32)> {
    if let Some((pts, count)) = update.pts().filter(|&(pts, _)| pts != 0) {
        return Some((channel.map_or(Key::Pts, Key::Channel), pts.wrapping_sub(count), pts));
    }
    update.qts().filter(|&qts| qts != 0).map(|qts| (Key::Qts, qts.wrapping_sub(1), qts))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Key {
    Pts,
    Qts,
    Seq,
    Channel(i64),
}

impl Key {
    pub(super) fn channel(self) -> Option<i64> {
        if let Key::Channel(id) = self { Some(id) } else { None }
    }
}

pub(super) enum Item {
    Update(base::Update, Arc<Entities>),
    Batch(Vec<base::Update>, Arc<Entities>, i32, bool),
    Counter,
}

#[derive(Debug, PartialEq)]
pub(super) struct Skipped {
    pub(super) key: Key,
    pub(super) from: i32,
    pub(super) to: i32,
    pub(super) reason: SkipReason,
}

pub(super) struct Pending {
    pub(super) key: Key,
    pub(super) before: i32,
    pub(super) after: i32,
    pub(super) item: Item,
}

#[derive(Default)]
pub(super) struct Tracker {
    pub(super) state: UpdateState,
    pub(super) pending: Vec<(Instant, Pending)>,
    pub(super) retries: Vec<(Instant, Key)>,
    // Per key, the counter value the cap dropped held updates up to, kept until a fetch for the key settles: a fetch
    // given up on reports that range as skipped. Qts has no range of its own to report, so a fetch given up on keeps
    // it, and a `Key::Qts` retry asks for the account's difference again.
    pub(super) dropped: Vec<(Key, i32)>,
    pub(super) failures: Vec<(Key, u32)>,
    pub(super) idle: Option<Instant>,
    pub(super) due: Vec<Key>,
    pub(super) ready: Vec<(base::Update, Arc<Entities>)>,
    // updatePtsChanged came, or getDifference refused the stored pts: the common box has to be read again with
    // updates.getState.
    pub(super) refetch: bool,
    // After a failed getState, when it may be asked again, and how many failed in a row.
    pub(super) refetch_after: Option<Instant>,
    pub(super) refetch_failures: u32,
}

impl Tracker {
    pub(super) fn set_state(&mut self, s: &types::updates::State) {
        let state = &mut self.state;
        (state.pts, state.qts, state.date, state.seq) = (s.pts, s.qts, s.date, s.seq);
    }

    /// The state updates.getState gave after updatePtsChanged, or after getDifference refused the stored pts.
    /// Updates held for a pts gap were numbered the old way, so they go, and so do the common box's updates in held
    /// seq batches, which would otherwise be offered to the new pts. Only that box was renumbered
    /// (https://core.telegram.org/constructor/updatePtsChanged), so held qts, channel and seq ones are checked against
    /// the fresh counters.
    pub(super) fn restate(&mut self, s: &types::updates::State) {
        self.set_state(s);
        self.pending.retain(|(_, p)| p.key != Key::Pts);
        self.dropped.retain(|(k, _)| *k != Key::Pts);
        for (_, p) in &mut self.pending {
            if let Item::Batch(updates, ..) = &mut p.item {
                updates.retain(|u| !matches!(counter_of(u, channel_of(u)), Some((Key::Pts, ..))));
            }
        }
        self.drain(Key::Qts);
        self.drain(Key::Seq);
    }

    /// Whether updates.getState is to be asked now: it was asked for, and no wait after a failed one runs.
    pub(super) fn refetch_now(&self, now: Instant) -> bool {
        self.refetch && self.refetch_after.is_none_or(|after| after <= now)
    }

    /// After an updates.getState. A success clears the wait. A failure is asked again after a wait that doubles from
    /// `GAP_TIMEOUT` up to the gap back-off's last (`backoff`), and lasts at least a FLOOD_WAIT's, as `recover` waits.
    /// It never gives up: until the state comes, nothing else can be fetched from the right pts.
    pub(super) fn refetched(&mut self, result: &Result<()>, now: Instant) {
        let Err(error) = result else {
            (self.refetch, self.refetch_after, self.refetch_failures) = (false, None, 0);
            return;
        };
        self.refetch = true;
        self.refetch_failures = self.refetch_failures.saturating_add(1);
        let wait = GAP_TIMEOUT * 2u32.pow(self.refetch_failures.min(MAX_RETRIES) - 1);
        let wait = error.flood_wait().map_or(wait, |flood| wait.max(flood));
        self.refetch_after = Some(now + wait);
    }

    pub(super) fn counter(&mut self, key: Key) -> &mut i32 {
        match key {
            Key::Pts => &mut self.state.pts,
            Key::Qts => &mut self.state.qts,
            Key::Seq => &mut self.state.seq,
            Key::Channel(id) => self.state.channels.entry(id).or_insert(0),
        }
    }

    pub(super) fn mark(&mut self, key: Key) {
        let key = if let Key::Channel(_) = key { key } else { Key::Pts };
        // A scheduled retry (a FLOOD_WAIT or a back-off) already covers it; asking sooner only fails again.
        if !self.due.contains(&key) && !self.retries.iter().any(|(_, k)| *k == key) {
            self.due.push(key);
        }
    }

    pub(super) fn emit(&mut self, update: base::Update, entities: &Arc<Entities>) {
        self.ready.push((update, entities.clone()));
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        let refetch = self.refetch_after.filter(|_| self.refetch);
        // While getState waits, no difference is asked for the common box, so what it holds waits for getState too;
        // a deadline already past would wake the loop for nothing, again and again.
        let pending = self.pending.iter().map(|(d, p)| match (refetch, p.key) {
            (Some(after), Key::Pts | Key::Qts | Key::Seq) => (*d).max(after),
            _ => *d,
        });
        let retries = self.retries.iter().map(|(d, _)| *d).chain(refetch);
        pending.chain(retries).chain(self.idle).min()
    }

    pub(super) fn touch(&mut self, now: Instant) {
        self.idle = Some(now + IDLE_TIMEOUT);
    }

    pub(super) fn update(&mut self, update: base::Update, entities: &Arc<Entities>, quiet: bool) {
        if let base::Update::UpdateChannelTooLong(u) = &update {
            // https://core.telegram.org/constructor/updateChannelTooLong: a channel with no stored pts is fetched from
            // the one given (probing from pts 1 is the alternative). A stored one is kept, since fetching
            // from it misses nothing; without either, `channel_difference` reports the channel's updates as skipped.
            // The value is trusted: one above the channel's real pts makes its updates look seen until an answer to
            // getChannelDifference carries the channel's pts, or PERSISTENT_TIMESTAMP_INVALID has it forgotten.
            if let Some(pts) = u.pts.filter(|&pts| pts != 0) {
                self.state.channels.entry(u.channel_id).or_insert(pts);
            }
            return self.mark(Key::Channel(u.channel_id));
        }
        // https://core.telegram.org/constructor/updatePtsChanged: the pts were renumbered. Raw handlers still get it.
        if matches!(update, base::Update::UpdatePtsChanged) {
            self.refetch = true;
        }
        let channel = channel_of(&update);
        let channel_message =
            matches!(update, base::Update::UpdateNewChannelMessage(_) | base::Update::UpdateEditChannelMessage(_));
        if channel.is_none() && channel_message {
            return;
        }
        let Some((key, before, after)) = counter_of(&update, channel) else {
            if !quiet {
                self.emit(update, entities);
            }
            return;
        };
        let item = if quiet { Item::Counter } else { Item::Update(update, entities.clone()) };
        self.offer(Pending { key, before, after, item });
    }

    pub(super) fn short(&mut self, pts: i32, count: i32, quiet: bool) {
        let before = pts.wrapping_sub(count);
        if quiet {
            self.offer(Pending { key: Key::Pts, before, after: pts, item: Item::Counter });
        } else if self.state.pts <= before {
            // Short updates lack the sender and chat; getDifference returns the full message.
            self.mark(Key::Pts);
        }
    }

    pub(super) fn batch(
        &mut self,
        updates: Vec<base::Update>,
        entities: Arc<Entities>,
        (date, seq_start, seq): (i32, i32, i32),
        quiet: bool,
    ) {
        if seq_start == 0 {
            for update in updates {
                self.update(update, &entities, quiet);
            }
            // https://core.telegram.org/api/updates#seq-checking-and-applying: "If seq_start === 0, the updates can
            // be applied", and an applied packet moves the state's date: the date moves with this packet whether or
            // not one of its updates is held for a gap.
            self.state.date = self.state.date.max(date);
        } else {
            let item = Item::Batch(updates, entities, date, quiet);
            self.offer(Pending { key: Key::Seq, before: seq_start.wrapping_sub(1), after: seq, item });
        }
    }

    pub(super) fn offer(&mut self, p: Pending) {
        let local = match p.key {
            Key::Channel(id) => *self.state.channels.entry(id).or_insert(p.before),
            key => *self.counter(key),
        };
        match local.cmp(&p.before) {
            Ordering::Greater => self.stale(p, false),
            Ordering::Equal => {
                let key = p.key;
                self.apply(p);
                self.drain(key);
            }
            Ordering::Less => {
                if self.pending.iter().filter(|(_, held)| held.key == p.key).count() >= MAX_PENDING {
                    let key = p.key;
                    if key == Key::Seq {
                        // Give the seq hole up, but release every held batch in order through each update's own
                        // key: the seq counter moves past the hole, so the next batches apply whatever the
                        // difference leaves seq at, and getDifference refetches the pts and qts the hole held.
                        self.pending.push((Instant::now(), p));
                        self.settle(|k| k == Key::Seq, None);
                    } else {
                        // The hole is too deep to fill from the held updates: give the key up to getDifference,
                        // which refetches them from the stored state. The range dropped is kept, so a fetch given
                        // up on still reports it.
                        let mut to = p.after;
                        self.pending.retain(|(_, held)| {
                            if held.key == key {
                                to = to.max(held.after);
                            }
                            held.key != key
                        });
                        match self.dropped.iter_mut().find(|(k, _)| *k == key) {
                            Some((_, lost)) => *lost = (*lost).max(to),
                            None => self.dropped.push((key, to)),
                        }
                    }
                    self.mark(key);
                    return;
                }
                self.pending.push((Instant::now() + GAP_TIMEOUT, p));
            }
        }
    }

    pub(super) fn drain(&mut self, key: Key) {
        loop {
            let local = *self.counter(key);
            let passed = |p: &Pending| p.key == key && p.before < local;
            if key == Key::Seq {
                // Passed batches go through `stale`, oldest first; only batches are keyed by seq.
                let oldest = |pending: &[(Instant, Pending)]| {
                    let candidates = pending.iter().enumerate().filter(|(_, (_, p))| passed(p));
                    candidates.min_by_key(|(_, (_, p))| p.before).map(|(i, _)| i)
                };
                while let Some(i) = oldest(&self.pending[..]) {
                    let (_, p) = self.pending.remove(i);
                    self.stale(p, true);
                }
            } else {
                // What `stale` does with an update or a counter: nothing.
                self.pending.retain(|(_, p)| !passed(p));
            }
            let Some(i) = self.pending.iter().position(|(_, p)| p.key == key && p.before == local) else { return };
            let (_, p) = self.pending.swap_remove(i);
            self.apply(p);
        }
    }

    /// An item its key says was applied already. The seq can move past a batch without its updates having been
    /// applied, through a getDifference, which brings channel updates only when it chooses to; so, as the spec orders,
    /// an update a pts or qts numbers is checked against its own counter, which delivers it when it is
    /// new and drops it when it is not. One that moves its counter by 0 (`pts_count` 0) can't be told from a copy
    /// already applied by that counter, the batch's seq being its only check, so it goes with the rest.
    /// updateChannelTooLong numbers nothing but is the only word that the channel has to be fetched, so it goes
    /// through again from a batch that was `held` and so never applied; one pushed again goes with the rest, since
    /// its copy was applied and asking again would only fetch the channel once more, or start one forgotten since.
    /// Two copies of one batch held for the same gap are both `held`, so the second's marker can ask for the channel
    /// once more, from the pts the first stored: one fetch at most, which misses nothing.
    fn stale(&mut self, p: Pending, held: bool) {
        let Item::Batch(updates, entities, _, quiet) = p.item else { return };
        for update in updates {
            let too_long = held && matches!(update, base::Update::UpdateChannelTooLong(_));
            if too_long || counter_of(&update, None).is_some_and(|(_, before, after)| before != after) {
                self.update(update, &entities, quiet);
            }
        }
    }

    pub(super) fn apply(&mut self, p: Pending) {
        let counter = self.counter(p.key);
        *counter = (*counter).max(p.after);
        match p.item {
            Item::Update(update, entities) => self.ready.push((update, entities)),
            Item::Batch(updates, entities, date, quiet) => {
                // Batches can arrive out of date order; the state's date only moves forward, or getDifference
                // would be asked from before updates already applied.
                self.state.date = self.state.date.max(date);
                for update in updates {
                    self.update(update, &entities, quiet);
                }
            }
            Item::Counter => {}
        }
    }

    pub(super) fn expire(&mut self, now: Instant) {
        for i in 0..self.pending.len() {
            if self.pending[i].0 <= now {
                self.mark(self.pending[i].1.key);
            }
        }
        let mut i = 0;
        while i < self.retries.len() {
            if self.retries[i].0 <= now {
                let (_, key) = self.retries.swap_remove(i);
                self.mark(key);
            } else {
                i += 1;
            }
        }
        if self.idle.is_some_and(|idle| idle <= now) {
            self.mark(Key::Pts);
            self.touch(now);
        }
    }

    /// The pts ranges given up on, when the fetch for `key` won't be retried.
    pub(super) fn recover(&mut self, result: &Result<()>, key: Key) -> Vec<Skipped> {
        let due = |k: Key| match key {
            Key::Channel(_) => k == key,
            _ => !matches!(k, Key::Channel(_)),
        };
        let flood = result.as_ref().err().and_then(Error::flood_wait);
        let retry = match (result, flood) {
            (Ok(()), _) => Err(None),
            // FLOOD_WAIT_X and friends: asking before X seconds pass only fails again.
            (_, Some(wait)) => Ok(wait.max(Duration::from_secs(1))),
            (Err(Error::Rpc(e)), _) if !(400..500).contains(&e.code) => self.backoff(key),
            (
                Err(Error::Io(_) | Error::Transport(_) | Error::Disconnected | Error::Timeout | Error::BadMessage(_)),
                _,
            ) => self.backoff(key),
            // 4xx refusals and bad answers fail the same way next time, so deliver what we hold and give up on the gap.
            (Err(_), _) => Err(Some(SkipReason::Refused)),
        };
        // A retry for the qts the cap dropped is covered by a fetch of the account's box too.
        self.retries.retain(|(_, k)| !due(*k));
        let delay = match retry {
            Ok(delay) => delay,
            Err(reason) => {
                self.failures.retain(|(k, _)| *k != key);
                let mut skipped = self.settle(due, reason);
                // What the cap dropped past the last update delivered is lost too, unless the fetch read it.
                let dropped = self.dropped.iter().find(|(k, _)| *k == key).map(|(_, to)| *to);
                // Only getDifference brings back the qts the cap dropped, so given up on, it is asked for again after
                // the back-off's longest wait; the stored qts stays below it until a fetch reads it.
                let qts = self.state.qts;
                let unread = |&(k, to): &(Key, i32)| reason.is_some() && due(k) && k == Key::Qts && qts < to;
                self.dropped.retain(|held| !due(held.0) || unread(held));
                if self.dropped.iter().any(unread) {
                    self.retries.push((Instant::now() + GAP_TIMEOUT * 2u32.pow(MAX_RETRIES - 1), Key::Qts));
                }
                if let (Some(reason), Some(to), Key::Pts | Key::Channel(_)) = (reason, dropped, key) {
                    let at = self.counter(key);
                    if *at < to {
                        skipped.push(Skipped { key, from: *at, to, reason });
                        *at = to;
                    }
                }
                // A gap only in qts, held or dropped by the cap, has no pts range: it is reported where pts is.
                if let (Some(reason), true, Key::Pts | Key::Channel(_)) = (reason, skipped.is_empty(), key) {
                    let at = *self.counter(key);
                    skipped.push(Skipped { key, from: at, to: at, reason });
                }
                return skipped;
            }
        };
        let deadline = Instant::now() + delay;
        for (d, _) in self.pending.iter_mut().filter(|(_, p)| due(p.key)) {
            *d = deadline;
        }
        // After updatesTooLong nothing may be pending, so the retry keeps its own deadline.
        self.retries.push((deadline, key));
        Vec::new()
    }

    fn backoff(&mut self, key: Key) -> std::result::Result<Duration, Option<SkipReason>> {
        let n = match self.failures.iter_mut().find(|(k, _)| *k == key) {
            Some((_, n)) => {
                *n += 1;
                *n
            }
            None => {
                self.failures.push((key, 1));
                1
            }
        };
        (n <= MAX_RETRIES).then(|| GAP_TIMEOUT * 2u32.pow(n - 1)).ok_or(Some(SkipReason::GaveUp))
    }

    /// Delivers what is held for the `due` keys; with a `reason`, the pts holes left before them are reported. With a
    /// `reason` the gap is given up on for what settling releases too: an update a held seq batch carried past a hole
    /// in a due key goes out, its hole reported, right after the batch and before the next one, instead of being held
    /// again for the fetch just given up on.
    pub(super) fn settle(&mut self, due: impl Fn(Key) -> bool, reason: Option<SkipReason>) -> Vec<Skipped> {
        let mut settled = self.take_due(&due);
        let mut skipped = Vec::new();
        while let Some(p) = settled.pop() {
            let batch = matches!(p.item, Item::Batch(..));
            let local = *self.counter(p.key);
            if local >= p.after {
                self.stale(p, true);
            } else {
                if let (Some(reason), Key::Pts | Key::Channel(_)) = (reason, p.key) {
                    if local < p.before {
                        skipped.push(Skipped { key: p.key, from: local, to: p.before, reason });
                    }
                }
                self.apply(p);
            }
            // Only batches release held updates, and what they release holds no batch.
            if batch && reason.is_some() {
                settled.extend(self.take_due(&due));
            }
        }
        skipped
    }

    /// Takes what is held for the `due` keys out, last first, so `pop` gives them in order.
    fn take_due(&mut self, due: &impl Fn(Key) -> bool) -> Vec<Pending> {
        let (settled, rest): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.pending).into_iter().partition(|(_, p)| due(p.key));
        self.pending = rest;
        let mut settled: Vec<Pending> = settled.into_iter().map(|(_, p)| p).collect();
        settled.sort_unstable_by_key(|p| std::cmp::Reverse((p.key, p.before)));
        settled
    }

    /// Drops the updates of channel `id` held for its own gap and inside batches held for a seq gap, and says whether
    /// there were any: a too-long difference stood in for them when it started the channel again.
    pub(super) fn drop_held(&mut self, id: i64) -> bool {
        let key = Key::Channel(id);
        let held = self.pending.len();
        self.pending.retain(|(_, p)| p.key != key);
        let mut dropped = self.pending.len() < held;
        for (_, p) in &mut self.pending {
            if let Item::Batch(updates, ..) = &mut p.item {
                let held = updates.len();
                updates.retain(|u| {
                    !too_long_for(u, id) && !matches!(counter_of(u, channel_of(u)), Some((k, ..)) if k == key)
                });
                dropped |= updates.len() < held;
            }
        }
        dropped
    }

    /// Forgets the pts stored for channel `id`, which Telegram called invalid, so the next update pushed for it starts
    /// it again. Its updateChannelTooLong held in batches for a seq gap goes, so it doesn't start the channel again at
    /// the pts it names; the channel's held updates that a pts numbers stay, and settled, start it at theirs, as a
    /// push would.
    pub(super) fn forget(&mut self, id: i64) {
        self.state.channels.remove(&id);
        for (_, p) in &mut self.pending {
            if let Item::Batch(updates, ..) = &mut p.item {
                updates.retain(|u| !too_long_for(u, id));
            }
        }
    }
}

/// Whether `update` is the updateChannelTooLong of channel `id`.
fn too_long_for(update: &base::Update, id: i64) -> bool {
    matches!(update, base::Update::UpdateChannelTooLong(u) if u.channel_id == id)
}

#[cfg(test)]
mod tests {
    use super::{
        Arc, Duration, Entities, Error, GAP_TIMEOUT, IDLE_TIMEOUT, Instant, Key, MAX_PENDING, MAX_RETRIES, SkipReason,
        Skipped, Tracker, UpdateState, base, types,
    };
    use crate::errors::RpcError;

    fn delete(pts: i32, pts_count: i32) -> base::Update {
        base::Update::UpdateDeleteMessages(Box::new(types::UpdateDeleteMessages {
            messages: Vec::new(),
            pts,
            pts_count,
        }))
    }

    fn stopped(qts: i32) -> base::Update {
        base::Update::UpdateBotStopped(Box::new(types::UpdateBotStopped { user_id: 1, date: 0, stopped: true, qts }))
    }

    fn channel(channel_id: i64, pts: i32) -> base::Update {
        base::Update::UpdateDeleteChannelMessages(Box::new(types::UpdateDeleteChannelMessages {
            channel_id,
            messages: Vec::new(),
            pts,
            pts_count: 1,
        }))
    }

    fn tracker(pts: i32, qts: i32, seq: i32) -> Tracker {
        Tracker { state: UpdateState { pts, qts, seq, ..UpdateState::default() }, ..Tracker::default() }
    }

    fn delivered(t: &mut Tracker) -> Vec<i32> {
        t.ready.drain(..).map(|(u, _)| u.pts().map_or_else(|| u.qts().unwrap_or(0), |(pts, _)| pts)).collect()
    }

    fn offline() -> Error {
        Error::Io(std::io::Error::other("offline"))
    }

    #[test]
    fn a_widget_update_moves_the_counter_of_the_chat_it_names() {
        use crate::utils::{get_channel_id, get_peer};
        let widget = |chat: i64, pts| {
            base::Update::UpdateMessageWidgetData(Box::new(types::UpdateMessageWidgetData {
                peer: get_peer(chat),
                msg_id: 1,
                public_data: None,
                public_data_hash: None,
                chat_data: None,
                pts,
                pts_count: 1,
            }))
        };
        let (mut t, e) = (tracker(10, 0, 0), Arc::default());
        t.state.channels.insert(5, 500);
        t.update(widget(get_channel_id(5), 501), &e, false);
        assert_eq!((delivered(&mut t), t.state.pts, t.state.channels[&5]), (vec![501], 10, 501));
        t.update(widget(7, 11), &e, false);
        assert_eq!((delivered(&mut t), t.state.pts, t.state.channels[&5]), (vec![11], 11, 501));
    }

    #[test]
    fn buffers_pts_gap_until_filled() {
        let (mut t, e) = (tracker(10, 0, 0), Arc::default());
        t.update(delete(12, 1), &e, false);
        assert!(delivered(&mut t).is_empty() && t.deadline().is_some());
        t.update(delete(11, 1), &e, false);
        assert_eq!((delivered(&mut t), t.state.pts, t.deadline()), (vec![11, 12], 12, None));
        t.update(delete(12, 1), &e, false);
        t.update(delete(14, 3), &e, false);
        assert_eq!((delivered(&mut t), t.pending.len()), (vec![], 0));
        t.update(delete(15, 3), &e, false);
        assert_eq!(delivered(&mut t), [15]);
    }

    #[test]
    fn a_key_over_the_pending_cap_falls_back_to_get_difference() {
        let (mut t, e) = (tracker(0, 0, 0), Arc::default());
        t.update(channel(5, 4), &e, false);
        t.update(channel(5, 6), &e, false);
        assert_eq!(delivered(&mut t), [4]);
        for pts in 2..=(MAX_PENDING as i32 + 1) {
            t.update(delete(pts, 1), &e, false);
        }
        assert_eq!((t.pending.len(), t.due.clone()), (MAX_PENDING + 1, vec![]));
        // The update past the cap hands the key to getDifference instead of growing the buffer; the other key keeps
        // its held updates, and neither counter moves.
        t.update(delete(MAX_PENDING as i32 + 2, 1), &e, false);
        assert_eq!((t.pending.len(), t.due.clone(), t.state.pts), (1, vec![Key::Pts], 0));

        // Per key: a channel over its own cap asks for that channel's difference, not the common box's.
        let (mut t, e) = (tracker(0, 0, 0), Arc::default());
        t.update(channel(5, 4), &e, false);
        for pts in 6..=(MAX_PENDING as i32 + 5) {
            t.update(channel(5, pts), &e, false);
        }
        assert_eq!((t.pending.len(), t.due.clone()), (MAX_PENDING, vec![]));
        t.update(channel(5, MAX_PENDING as i32 + 6), &e, false);
        assert_eq!((t.pending.len(), t.due.clone()), (0, vec![Key::Channel(5)]));
    }

    // Seq 2 never comes; each batch after it carries the next update of channel 5 and one that moves no counter.
    fn hold_seq_batches(t: &mut Tracker, e: &Arc<Entities>) -> i32 {
        for n in 1..=MAX_PENDING as i32 {
            t.batch(vec![channel(5, n), base::Update::UpdateConfig], Arc::clone(e), (n, n + 2, n + 2), false);
        }
        assert_eq!((t.ready.len(), t.pending.len(), t.due.clone()), (0, MAX_PENDING, vec![]));
        let last = MAX_PENDING as i32 + 1;
        t.batch(vec![channel(5, last)], Arc::clone(e), (last, last + 2, last + 2), false);
        last
    }

    #[test]
    fn seq_batches_over_the_cap_are_released_not_dropped() {
        let (mut t, e) = (tracker(0, 0, 1), Arc::default());
        let last = hold_seq_batches(&mut t, &e);
        // getDifference may not bring back channel updates or ones that move no counter, so every held batch goes
        // out in seq order through its updates' own keys before getDifference fetches what the hole held.
        let mut expected: Vec<i32> = (1..last).flat_map(|n| [n, 0]).collect();
        expected.push(last);
        let s = &t.state;
        assert_eq!((s.seq, s.date, s.channels[&5], s.pts), (last + 2, last, last, 0));
        assert_eq!((delivered(&mut t), t.pending.len(), t.due.clone()), (expected, 0, vec![Key::Pts]));
    }

    #[test]
    fn a_difference_that_leaves_seq_alone_does_not_refill_the_cap() {
        let (mut t, e) = (tracker(0, 0, 1), Arc::default());
        let last = hold_seq_batches(&mut t, &e);
        t.ready.clear();
        // updates.differenceTooLong with an unchanged pts sets no state, so seq stays where the release left it.
        assert_eq!(t.due.pop(), Some(Key::Pts));
        assert_eq!(t.recover(&Ok(()), Key::Pts), []);
        // The next batch follows on and goes straight out: nothing builds up towards the cap again.
        t.batch(vec![channel(5, last + 1)], e, (last + 1, last + 3, last + 3), false);
        assert_eq!((delivered(&mut t), t.pending.len(), t.due.clone()), (vec![last + 1], 0, vec![]));
        assert_eq!(t.state.seq, last + 3);
    }

    #[test]
    fn giving_up_after_the_cap_reports_what_it_dropped() {
        let (mut t, e) = (tracker(0, 0, 0), Arc::default());
        // A retry is already scheduled when pts 1 goes missing and the cap is reached, so marking the key is a no-op.
        t.recover(&Err(offline()), Key::Pts);
        let last = MAX_PENDING as i32 + 2;
        for pts in 2..=last {
            t.update(delete(pts, 1), &e, false);
        }
        assert_eq!((t.pending.len(), t.due.clone()), (0, vec![]));
        let skipped = t.recover(&Err(Error::Rpc(RpcError::parse(400, "CHANNEL_PRIVATE"))), Key::Pts);
        assert_eq!(skipped, [Skipped { key: Key::Pts, from: 0, to: last, reason: SkipReason::Refused }]);
        // The counter moves past what was given up on, so the next update goes straight out.
        t.update(delete(last + 1, 1), &e, false);
        assert_eq!((delivered(&mut t), t.state.pts), (vec![last + 1], last + 1));

        // A fetch that reads the hole forgets the dropped range: nothing is reported when a later one gives up.
        let (mut t, e) = (tracker(0, 0, 0), Arc::default());
        for pts in 2..=last {
            t.update(delete(pts, 1), &e, false);
        }
        t.state.pts = last;
        assert_eq!(t.recover(&Ok(()), Key::Pts), []);
        let refused = t.recover(&Err(Error::Rpc(RpcError::parse(400, "CHANNEL_PRIVATE"))), Key::Pts);
        assert_eq!(refused, [Skipped { key: Key::Pts, from: last, to: last, reason: SkipReason::Refused }]);
    }

    #[test]
    fn a_fetch_given_up_on_asks_again_for_the_qts_the_cap_dropped() {
        let (mut t, e) = (tracker(10, 0, 0), Arc::default());
        // qts 1 never comes; one past the cap, the held ones are dropped for getDifference to bring back.
        let last = MAX_PENDING as i32 + 2;
        for qts in 2..=last {
            t.update(stopped(qts), &e, false);
        }
        assert_eq!((t.pending.len(), t.due.clone()), (0, vec![Key::Pts]));
        t.due.clear();
        let skipped = t.recover(&Err(Error::Rpc(RpcError::parse(400, "CHANNEL_PRIVATE"))), Key::Pts);
        assert_eq!(skipped, [Skipped { key: Key::Pts, from: 10, to: 10, reason: SkipReason::Refused }]);
        // The stored qts stays below them, and the gap stays marked: a later fetch is asked for.
        assert_eq!((t.state.qts, t.deadline().is_some()), (0, true));
        t.expire(Instant::now() + GAP_TIMEOUT * 2u32.pow(MAX_RETRIES - 1));
        assert_eq!(t.due, [Key::Pts]);
        // Given up on again, it is asked for again; read, it is settled and nothing more is asked.
        t.due.clear();
        t.recover(&Err(Error::Rpc(RpcError::parse(400, "CHANNEL_PRIVATE"))), Key::Pts);
        assert!(t.deadline().is_some());
        t.state.qts = last;
        assert_eq!(t.recover(&Ok(()), Key::Pts), []);
        assert_eq!((t.dropped.clone(), t.deadline()), (vec![], None));
    }

    #[test]
    fn expired_gap_requests_difference() {
        let (mut t, e) = (tracker(10, 0, 0), Arc::default());
        t.update(delete(12, 1), &e, false);
        t.expire(Instant::now());
        assert!(t.due.is_empty());
        t.expire(Instant::now() + GAP_TIMEOUT);
        assert_eq!(t.due, [Key::Pts]);
    }

    #[test]
    fn difference_covers_buffered_updates() {
        let (mut t, e) = (tracker(10, 0, 0), Arc::default());
        t.update(delete(12, 1), &e, false);
        t.update(delete(14, 1), &e, false);
        t.state.pts = 12;
        t.settle(|key| key == Key::Pts, None);
        assert_eq!((delivered(&mut t), t.state.pts, t.pending.len()), (vec![14], 14, 0));
    }

    #[test]
    fn empty_difference_moves_qts_forward() {
        let (mut t, e) = (tracker(0, 5, 0), Arc::default());
        t.update(stopped(7), &e, false);
        assert!(delivered(&mut t).is_empty());
        t.settle(|key| !matches!(key, Key::Channel(_)), None);
        assert_eq!((delivered(&mut t), t.state.qts), (vec![7], 7));
        t.update(stopped(8), &e, false);
        assert_eq!(delivered(&mut t), [8]);
    }

    #[test]
    fn seq_gap_buffers_whole_batch() {
        let (mut t, e) = (tracker(10, 0, 1), Arc::default());
        t.batch(vec![delete(12, 1)], Arc::clone(&e), (5, 3, 3), false);
        assert!(delivered(&mut t).is_empty());
        t.batch(vec![delete(11, 1)], Arc::clone(&e), (4, 2, 2), false);
        let s = &t.state;
        assert_eq!((s.seq, s.date, s.pts), (3, 5, 12));
        assert_eq!(delivered(&mut t), [11, 12]);
        // Seq 3 was applied: of the same batch again, the update its own counter has seen and the uncounted one go.
        t.batch(vec![delete(12, 1), base::Update::UpdateConfig], e, (6, 3, 3), false);
        assert!(delivered(&mut t).is_empty());
    }

    #[test]
    fn a_stale_seq_batch_still_applies_what_its_own_counters_have_not_seen() {
        let (mut t, e) = (tracker(10, 0, 5), Arc::default());
        t.state.channels.insert(5, 3);
        t.state.channels.insert(6, 2);
        // Seq 4 came through a getDifference that brought no channel updates: channel 5's is new, channel 6's and the
        // common box's were seen, and the uncounted one came with seq 4.
        let updates = vec![channel(5, 4), channel(6, 2), delete(10, 1), base::Update::UpdateConfig];
        t.batch(updates, e, (9, 4, 4), false);
        let s = &t.state;
        assert_eq!((s.seq, s.date, s.channels[&5], s.channels[&6], s.pts), (5, 0, 4, 2, 10));
        assert_eq!((delivered(&mut t), t.pending.len()), (vec![4], 0));
    }

    #[test]
    fn a_held_seq_batch_the_seq_passes_still_applies_its_counted_updates() {
        // A later batch passes the held one's seq: the held one's channel update is still new for the channel.
        let (mut t, e) = (tracker(0, 0, 1), Arc::default());
        t.batch(vec![channel(5, 1)], Arc::clone(&e), (1, 3, 3), false);
        t.batch(vec![base::Update::UpdateConfig], Arc::clone(&e), (2, 2, 4), false);
        let s = &t.state;
        assert_eq!((s.seq, s.channels[&5], t.pending.len()), (4, 1, 0));
        assert_eq!(delivered(&mut t), [0, 1]);

        // A later batch covers the held one's seq and carries its channel update too, which goes out once.
        let (mut t, e) = (tracker(0, 0, 1), Arc::default());
        t.batch(vec![channel(5, 1), base::Update::UpdateConfig], Arc::clone(&e), (1, 3, 3), false);
        t.batch(vec![channel(5, 1), channel(5, 2), base::Update::UpdateConfig], Arc::clone(&e), (2, 2, 4), false);
        assert_eq!((delivered(&mut t), t.state.seq, t.pending.len()), (vec![1, 2, 0], 4, 0));

        // A getDifference moves seq past a held batch: its channel update is still new for the channel.
        let (mut t, e) = (tracker(0, 0, 1), Arc::default());
        t.batch(vec![channel(5, 1), base::Update::UpdateConfig], e, (1, 3, 3), false);
        t.state.seq = 3;
        t.settle(|key| !matches!(key, Key::Channel(_)), None);
        assert_eq!((delivered(&mut t), t.state.channels[&5], t.pending.len()), (vec![1], 1, 0));
    }

    #[test]
    fn a_stale_seq_batch_still_asks_for_the_channel_its_too_long_names() {
        // Seq 2 comes after seq 3, which holds the only word that channel 5 has to be fetched.
        let (mut t, e) = (tracker(10, 0, 1), Arc::default());
        let too_long = types::UpdateChannelTooLong {
            channel_id: 5,
            pts: Some(5),
            last_msg_id: None,
            last_msg_date: None,
            last_message: None,
            read_inbox_max_id: None,
            read_outbox_max_id: None,
        };
        t.batch(vec![base::Update::UpdateChannelTooLong(Box::new(too_long))], Arc::clone(&e), (0, 3, 3), false);
        assert!(t.due.is_empty());
        t.batch(vec![base::Update::UpdateConfig], e, (0, 2, 3), false);
        let s = &t.state;
        assert_eq!((s.seq, s.channels.get(&5), t.pending.len()), (3, Some(&5), 0));
        assert_eq!((t.due.clone(), delivered(&mut t)), (vec![Key::Channel(5)], vec![0]));
    }

    #[test]
    fn a_too_long_in_a_batch_pushed_again_neither_starts_nor_asks_for_its_channel() {
        // Seq 2 was applied: a copy of its batch doesn't start channel 5, never known or forgotten since, or fetch it.
        let (mut t, e) = (tracker(10, 0, 3), Arc::default());
        let too_long = types::UpdateChannelTooLong {
            channel_id: 5,
            pts: Some(5),
            last_msg_id: None,
            last_msg_date: None,
            last_message: None,
            read_inbox_max_id: None,
            read_outbox_max_id: None,
        };
        t.batch(vec![base::Update::UpdateChannelTooLong(Box::new(too_long))], e, (0, 2, 2), false);
        assert_eq!((t.state.channels.get(&5), t.due.clone(), t.pending.len()), (None, vec![], 0));
        assert!(delivered(&mut t).is_empty());
    }

    #[test]
    fn a_forgotten_channel_is_not_started_again_by_a_too_long_held_from_before() {
        let too_long = || {
            let u = types::UpdateChannelTooLong {
                channel_id: 5,
                pts: Some(5),
                last_msg_id: None,
                last_msg_date: None,
                last_message: None,
                read_inbox_max_id: None,
                read_outbox_max_id: None,
            };
            base::Update::UpdateChannelTooLong(Box::new(u))
        };
        // PERSISTENT_TIMESTAMP_INVALID forgets channel 5 while seq 3 holds its marker; then seq 2 comes.
        let (mut t, e) = (tracker(10, 0, 1), Arc::default());
        t.state.channels.insert(5, 3);
        t.batch(vec![too_long()], Arc::clone(&e), (0, 3, 3), false);
        t.forget(5);
        t.batch(vec![base::Update::UpdateConfig], Arc::clone(&e), (0, 2, 3), false);
        assert_eq!((t.state.channels.get(&5).copied(), t.due.clone(), delivered(&mut t)), (None, vec![], vec![0]));

        // A channel difference too long to carry a pts drops it too, before a getDifference moves seq past it.
        let mut t = tracker(10, 0, 1);
        t.batch(vec![too_long()], e, (0, 3, 3), false);
        assert!(t.drop_held(5));
        t.state.seq = 3;
        t.settle(|key| !matches!(key, Key::Channel(_)), None);
        assert_eq!((t.state.channels.get(&5), t.due.clone()), (None, vec![]));
    }

    #[test]
    fn a_stale_seq_batch_never_delivers_an_update_that_moves_no_counter_again() {
        // Seq 2 again: delete(10, 0) moves pts by 0, so only the batch's seq tells the copy from the original.
        let (mut t, e) = (tracker(10, 0, 1), Arc::default());
        t.batch(vec![delete(10, 0)], Arc::clone(&e), (1, 2, 2), false);
        assert_eq!(delivered(&mut t), [10]);
        t.batch(vec![delete(10, 0)], Arc::clone(&e), (1, 2, 2), false);
        assert_eq!((delivered(&mut t), t.state.pts, t.pending.len()), (vec![], 10, 0));

        // A getDifference hands the update over itself and moves seq past the batch held with it.
        let (mut t, e) = (tracker(10, 0, 1), Arc::default());
        t.batch(vec![delete(10, 0)], Arc::clone(&e), (1, 3, 3), false);
        t.emit(delete(10, 0), &e);
        t.state.seq = 3;
        t.settle(|key| !matches!(key, Key::Channel(_)), None);
        assert_eq!((delivered(&mut t), t.pending.len()), (vec![10], 0));
    }

    #[test]
    fn updates_pts_changed_drops_the_old_numbered_updates_of_held_seq_batches() {
        let (mut t, e) = (tracker(10, 0, 1), Arc::default());
        t.batch(vec![delete(500, 1), channel(5, 1)], Arc::clone(&e), (1, 3, 3), false);
        t.batch(vec![delete(501, 1), base::Update::UpdateConfig], e, (1, 4, 4), false);
        // getState renumbered pts down to 3 and put seq at 3: one held batch has passed, the next follows on.
        t.restate(&types::updates::State { pts: 3, qts: 0, date: 0, seq: 3, unread_count: 0 });
        let s = &t.state;
        assert_eq!((s.pts, s.seq, s.channels[&5], t.pending.len()), (3, 4, 1, 0));
        assert_eq!(delivered(&mut t), [1, 0]);
    }

    #[test]
    fn updates_with_a_pts_or_qts_of_0_go_out_and_move_no_counter() {
        let (mut t, e) = (tracker(10, 5, 0), Arc::default());
        t.update(delete(0, 0), &e, false);
        t.update(stopped(0), &e, false);
        t.update(channel(5, 0), &e, false);
        assert_eq!(delivered(&mut t), [0, 0, 0]);
        let s = &t.state;
        assert_eq!((s.pts, s.qts, s.channels.get(&5), t.pending.len()), (10, 5, None, 0));
        // Quiet, one is neither delivered nor counted; the next numbered update follows on as before.
        t.update(delete(0, 1), &e, true);
        t.update(delete(11, 1), &e, false);
        assert_eq!((delivered(&mut t), t.state.pts), (vec![11], 11));
        t.update(stopped(6), &e, false);
        assert_eq!((delivered(&mut t), t.state.qts), (vec![6], 6));

        // A channel with a stored counter, the case the rule is for: against 20, pts 0 would pass for one seen.
        t.state.channels.insert(5, 20);
        t.update(channel(5, 0), &e, false);
        assert_eq!((delivered(&mut t), t.state.channels[&5], t.pending.len()), (vec![0], 20, 0));
        t.update(channel(5, 21), &e, false);
        assert_eq!((delivered(&mut t), t.state.channels[&5]), (vec![21], 21));
    }

    #[test]
    fn channel_too_long_starts_an_unknown_channel_at_the_pts_given() {
        let (mut t, e) = (tracker(0, 0, 0), Arc::default());
        let too_long = |channel_id, pts| {
            let u = types::UpdateChannelTooLong {
                channel_id,
                pts,
                last_msg_id: None,
                last_msg_date: None,
                last_message: None,
                read_inbox_max_id: None,
                read_outbox_max_id: None,
            };
            base::Update::UpdateChannelTooLong(Box::new(u))
        };
        t.state.channels.insert(6, 7);
        t.update(too_long(5, Some(40)), &e, false);
        t.update(too_long(6, Some(40)), &e, false);
        t.update(too_long(8, None), &e, false);
        t.update(too_long(9, Some(0)), &e, false);
        // A stored pts is kept, since fetching from it misses nothing; with none at all there is nothing to store.
        let stored: Vec<_> = [5_i64, 6, 8, 9].iter().map(|id| t.state.channels.get(id).copied()).collect();
        assert_eq!(stored, [Some(40), Some(7), None, None]);
        let due = [5, 6, 8, 9].map(Key::Channel).to_vec();
        assert_eq!((t.due.clone(), delivered(&mut t)), (due, vec![]));
    }

    #[test]
    fn an_older_batch_does_not_move_the_date_back() {
        let (mut t, e) = (tracker(10, 0, 1), Arc::default());
        t.batch(vec![delete(11, 1)], Arc::clone(&e), (5, 2, 2), false);
        assert_eq!((t.state.seq, t.state.date), (2, 5));
        t.batch(vec![delete(12, 1)], e, (4, 3, 3), false);
        assert_eq!((delivered(&mut t), t.state.seq, t.state.date), (vec![11, 12], 3, 5));
    }

    #[test]
    fn quiet_updates_move_counters_silently() {
        let (mut t, e) = (tracker(10, 0, 0), Arc::default());
        t.short(12, 1, true);
        t.update(delete(11, 1), &e, false);
        assert_eq!((delivered(&mut t), t.state.pts), (vec![11], 12));
        t.update(delete(13, 1), &e, true);
        assert_eq!((delivered(&mut t), t.state.pts), (vec![], 13));
    }

    #[test]
    fn failed_difference_keeps_the_gap() {
        let (mut t, e) = (tracker(10, 0, 0), Arc::default());
        t.update(delete(12, 1), &e, false);
        t.recover(&Err(offline()), Key::Pts);
        t.recover(&Err(Error::Timeout), Key::Pts);
        assert_eq!((delivered(&mut t), t.state.pts, t.pending.len()), (vec![], 10, 1));
        t.update(delete(11, 1), &e, false);
        assert_eq!(delivered(&mut t), [11, 12]);
    }

    #[test]
    fn refused_difference_delivers_held_updates() {
        let (mut t, e) = (tracker(10, 0, 0), Arc::default());
        t.update(delete(12, 1), &e, false);
        let skipped = t.recover(&Err(Error::Rpc(RpcError::parse(400, "CHANNEL_PRIVATE"))), Key::Pts);
        assert_eq!(skipped, [Skipped { key: Key::Pts, from: 10, to: 11, reason: SkipReason::Refused }]);
        assert_eq!(delivered(&mut t), [12]);
        t.update(delete(14, 1), &e, false);
        t.recover(&Err(Error::Unexpected("bad difference")), Key::Pts);
        assert_eq!((delivered(&mut t), t.pending.len(), t.deadline()), (vec![14], 0, None));
    }

    #[test]
    fn a_refused_difference_delivers_what_a_released_seq_batch_held_past_the_gap() {
        // Held for seq 2, carrying pts 12 past the hole at 11 that the refused difference gave up on.
        let (mut t, e) = (tracker(10, 0, 1), Arc::default());
        t.batch(vec![delete(12, 1)], e, (0, 3, 3), false);
        let skipped = t.recover(&Err(Error::Rpc(RpcError::parse(400, "CHAT_INVALID"))), Key::Pts);
        assert_eq!(skipped, [Skipped { key: Key::Pts, from: 10, to: 11, reason: SkipReason::Refused }]);
        let s = &t.state;
        assert_eq!((s.pts, s.seq, t.pending.len(), t.deadline()), (12, 3, 0, None));
        assert_eq!(delivered(&mut t), [12]);
        // Nothing is held for the gap again, so the same difference isn't asked once more.
        t.expire(Instant::now() + GAP_TIMEOUT);
        assert!(t.due.is_empty());
    }

    #[test]
    fn a_refused_difference_keeps_seq_order_across_the_batches_it_releases() {
        // Seq 1 never comes: seq 2 carries pts 12 past the hole at 11, and seq 3 an update that moves no counter.
        let (mut t, e) = (tracker(10, 0, 0), Arc::default());
        t.batch(vec![delete(12, 1)], Arc::clone(&e), (0, 2, 2), false);
        t.batch(vec![base::Update::UpdateConfig], e, (0, 3, 3), false);
        let skipped = t.recover(&Err(Error::Rpc(RpcError::parse(400, "CHAT_INVALID"))), Key::Pts);
        assert_eq!(skipped, [Skipped { key: Key::Pts, from: 10, to: 11, reason: SkipReason::Refused }]);
        let s = &t.state;
        assert_eq!((s.pts, s.seq, t.pending.len()), (12, 3, 0));
        assert_eq!(delivered(&mut t), [12, 0]);
    }

    #[test]
    fn silence_requests_difference() {
        let mut t = tracker(10, 0, 0);
        let start = Instant::now();
        t.touch(start);
        t.expire(start + IDLE_TIMEOUT - GAP_TIMEOUT);
        t.touch(start + GAP_TIMEOUT);
        t.expire(start + IDLE_TIMEOUT);
        assert!(t.due.is_empty());
        t.expire(start + GAP_TIMEOUT + IDLE_TIMEOUT);
        assert_eq!((t.due.clone(), t.deadline()), (vec![Key::Pts], Some(start + GAP_TIMEOUT + 2 * IDLE_TIMEOUT)));
    }

    #[test]
    fn flood_wait_retries_after_the_wait() {
        let (mut t, e) = (tracker(10, 0, 0), Arc::default());
        t.update(delete(12, 1), &e, false);
        t.recover(&Err(Error::Rpc(RpcError::parse(420, "FLOOD_WAIT_30"))), Key::Pts);
        assert!(delivered(&mut t).is_empty());
        t.expire(Instant::now() + GAP_TIMEOUT);
        assert!(t.due.is_empty());
        t.expire(Instant::now() + Duration::from_secs(31));
        assert_eq!(t.due, [Key::Pts]);
    }

    #[test]
    fn new_gaps_wait_for_a_scheduled_retry() {
        let mut t = tracker(10, 0, 0);
        t.recover(&Err(Error::Rpc(RpcError::parse(420, "FLOOD_WAIT_30"))), Key::Pts);
        t.mark(Key::Pts);
        t.mark(Key::Qts);
        assert!(t.due.is_empty());
        t.expire(Instant::now() + Duration::from_secs(31));
        assert_eq!(t.due, [Key::Pts]);
    }

    #[test]
    fn failed_catch_up_retries_with_nothing_held() {
        let mut t = tracker(10, 0, 0);
        t.recover(&Err(offline()), Key::Pts);
        t.recover(&Err(offline()), Key::Channel(1));
        assert!(t.deadline().is_some());
        t.expire(Instant::now() + GAP_TIMEOUT);
        assert_eq!((t.due.clone(), t.deadline()), (vec![Key::Pts, Key::Channel(1)], None));
        t.recover(&Err(offline()), Key::Pts);
        t.recover(&Ok(()), Key::Pts);
        assert!(t.deadline().is_none());
    }

    #[test]
    fn repeated_failures_back_off_then_give_up() {
        let (mut t, e) = (tracker(10, 0, 0), Arc::default());
        t.update(delete(12, 1), &e, false);
        for n in 0..5 {
            let start = Instant::now();
            t.recover(&Err(offline()), Key::Pts);
            assert!(t.deadline() >= Some(start + GAP_TIMEOUT * 2u32.pow(n)));
        }
        let skipped = t.recover(&Err(offline()), Key::Pts);
        assert_eq!(skipped, [Skipped { key: Key::Pts, from: 10, to: 11, reason: SkipReason::GaveUp }]);
        assert_eq!((delivered(&mut t), t.pending.len(), t.deadline()), (vec![12], 0, None));
    }

    #[test]
    fn giving_up_with_nothing_held_reports_where_it_stopped() {
        let mut t = tracker(0, 0, 0);
        t.state.channels.insert(1, 7);
        let skipped = t.recover(&Err(Error::Rpc(RpcError::parse(400, "CHANNEL_PRIVATE"))), Key::Channel(1));
        assert_eq!(skipped, [Skipped { key: Key::Channel(1), from: 7, to: 7, reason: SkipReason::Refused }]);
        assert!(t.recover(&Ok(()), Key::Pts).is_empty());
    }

    #[test]
    fn quiet_channel_updates_move_channel_counters() {
        let (mut t, e) = (tracker(10, 0, 0), Arc::default());
        t.update(channel(5, 20), &e, true);
        t.update(channel(5, 21), &e, false);
        assert_eq!((delivered(&mut t), t.state.channels[&5], t.state.pts), (vec![21], 21, 10));
    }

    #[test]
    fn channel_message_without_peer_is_skipped() {
        let (mut t, e) = (tracker(10, 0, 0), Arc::default());
        let message = base::Message::MessageEmpty(Box::new(types::MessageEmpty { id: 1, peer_id: None }));
        let update = types::UpdateNewChannelMessage { message, pts: 11, pts_count: 1 };
        t.update(base::Update::UpdateNewChannelMessage(Box::new(update)), &e, false);
        assert_eq!((delivered(&mut t), t.state.pts, t.pending.len()), (vec![], 10, 0));
    }

    #[test]
    fn channel_gaps_are_per_channel() {
        let (mut t, e) = (tracker(0, 0, 0), Arc::default());
        t.update(channel(1, 5), &e, false);
        t.update(channel(2, 9), &e, false);
        assert_eq!(delivered(&mut t), [5, 9]);
        t.update(channel(1, 7), &e, false);
        t.update(channel(2, 10), &e, false);
        assert_eq!(delivered(&mut t), [10]);
        t.expire(Instant::now() + GAP_TIMEOUT);
        let too_long = types::UpdateChannelTooLong {
            channel_id: 1,
            pts: None,
            last_msg_id: None,
            last_msg_date: None,
            last_message: None,
            read_inbox_max_id: None,
            read_outbox_max_id: None,
        };
        t.update(base::Update::UpdateChannelTooLong(Box::new(too_long)), &e, false);
        assert_eq!(t.due, [Key::Channel(1)]);
        t.state.channels.insert(1, 7);
        t.settle(|key| key == Key::Channel(1), None);
        assert_eq!((delivered(&mut t), t.pending.len()), (vec![], 0));
    }

    #[test]
    fn deleting_up_to_a_message_moves_the_box_of_its_chat() {
        let (mut t, e) = (tracker(10, 0, 0), Arc::default());
        t.state.channels.insert(5, 20);
        let up_to = |peer, pts| {
            let u = types::UpdateDeleteMessagesUpTo { peer, top_msg_id: None, max_id: 3, pts, pts_count: 1 };
            base::Update::UpdateDeleteMessagesUpTo(Box::new(u))
        };
        t.update(up_to(base::Peer::PeerChannel(types::PeerChannel { channel_id: 5 }), 21), &e, false);
        assert_eq!((delivered(&mut t), t.state.pts, t.state.channels[&5]), (vec![21], 10, 21));
        t.update(up_to(base::Peer::PeerUser(types::PeerUser { user_id: 7 }), 11), &e, false);
        assert_eq!((delivered(&mut t), t.state.pts, t.state.channels[&5]), (vec![11], 11, 21));
    }

    #[test]
    fn a_refused_qts_fetch_is_not_reported_as_a_pts_range() {
        let mut t = tracker(10, 5, 0);
        let refused = Err(Error::Rpc(crate::errors::RpcError::parse(400, "CHANNEL_PRIVATE")));
        assert_eq!(t.recover(&refused, Key::Qts), []);
    }
}
