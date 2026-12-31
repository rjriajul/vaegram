//! Spends an account's file quota the way Telegram counts it.
//!
//! Telegram takes [`QUOTA`] bytes of file parts from a bot, or a user account without Premium, in a window of
//! [`WINDOW`], uploads and downloads apart, and refuses the rest with a FLOOD_WAIT until the window is over. The window
//! opens with the first part after the last one ended. So the parts go faster than the quota's average and wait for the
//! next window: a transfer then ends as soon as its last window's parts are through, and a part refused on the way
//! still finds room in its own window.
//!
//! Measured 2026-12-31 with one bot on DC1 from GitHub-hosted runners, 2,000 MiB each way: 100 MiB was taken in each
//! window, to the part, and 32 MiB in each second within one, whether in parts of 512 KiB or 1 MiB. The parts go at an
//! even [`BURST`] below that, not all at once: after a pause a connection is slow again, and a part's trip then took
//! 130 ms and more in place of 40, so windows opened late and 459 to 1,085 upload parts were refused in place of 18
//! to 117. The seconds of the FLOOD_WAIT are rounded up from whole seconds of the server's clock, so sleeping them off
//! loses up to a second of the next window.
//!
//! A user account without Premium has a second limit, whose FLOOD_PREMIUM_WAIT names 3 seconds: 300 MiB in 15 seconds,
//! the parts refused included. Measured the same day with one such account on DC1, 3 runs of 2,000 MiB each way: every
//! one came when about that much had been sent. So its refused parts stay counted, and three windows never send more.
//! What is still refused then is the first part or two of a window that came a moment early, as with a bot: the parts
//! sent 20 ms later were taken. Sleeping off the 3 seconds cost half a window each time.
//! A longer FLOOD_PREMIUM_WAIT is slept, by every part: the same account later got only 150 MiB in 15 seconds, and
//! was told to wait the 9 or 10 seconds left.

use std::sync::Mutex;
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

/// The bytes of file parts Telegram takes from an account in a [`WINDOW`], in each direction.
const QUOTA: u64 = 100 << 20;
const WINDOW: Duration = Duration::from_secs(5);
/// A FLOOD_WAIT of more seconds than this isn't about the window: it says one more than the window has at most.
pub(crate) const LONGEST_WAIT: Duration = Duration::from_secs(WINDOW.as_secs() + 1);
/// The bytes a second parts go at within a window: under 32 MiB in any second, also when some come late and bunched.
const BURST: u64 = 28 << 20;
/// How long after a window the next one's first part goes. A part that comes too early is only refused.
const EDGE: Duration = Duration::from_millis(2);
/// How long no part goes after a refusal; each further one doubles it.
const FIRST_HOLD: Duration = Duration::from_millis(20);
/// The longest a named wait holds the other parts: the 15 seconds the second limit counts in. A longer one is for the
/// retry policy of each part to answer.
const LONGEST_HOLD: Duration = Duration::from_secs(3 * WINDOW.as_secs());
/// The parts that may go at once after a late one, to catch up with the pace.
const CATCH_UP: u32 = 4;

pub(crate) struct Quota {
    /// A refused part's bytes stay counted.
    user: bool,
    /// Held by the part whose turn is next, so the parts go in the order they came.
    turn: tokio::sync::Mutex<()>,
    /// Tells the part whose turn it is that the window got room again.
    room: Notify,
    state: Mutex<State>,
}

struct State {
    window: u64,
    /// When the window's first part went: the first that was taken, once one was.
    opened: Instant,
    taken: bool,
    /// The bytes sent in the window and not refused.
    used: u64,
    /// When the next part may go by the pace.
    next: Instant,
    /// No part goes before this, and the refusals in a row that led to it.
    held: Instant,
    refusals: u32,
    /// When the hold was set: refusals of parts sent before it tell nothing new.
    held_at: Option<Instant>,
}

/// A part's place in a window.
#[derive(Clone, Copy)]
pub(crate) struct Sent {
    window: u64,
    at: Instant,
    bytes: u64,
}

impl Quota {
    pub(crate) fn new(user: bool) -> Quota {
        let now = Instant::now();
        let state =
            State { window: 0, opened: now, taken: false, used: 0, next: now, held: now, refusals: 0, held_at: None };
        Quota { user, turn: tokio::sync::Mutex::new(()), room: Notify::new(), state: Mutex::new(state) }
    }

    /// Returns once a part of `bytes` may go. What became of it goes to [`taken`](Self::taken) or
    /// [`refused`](Self::refused).
    pub(crate) async fn pace(&self, bytes: u64) -> Sent {
        let _turn = self.turn.lock().await;
        loop {
            let now = Instant::now();
            let until = match self.state.lock().unwrap().take(bytes, now) {
                Ok(sent) => return sent,
                Err(until) => until,
            };
            tokio::select! {
                () = tokio::time::sleep_until(until) => {}
                () = self.room.notified() => {}
            }
        }
    }

    /// Telegram took the part.
    pub(crate) fn taken(&self, sent: Sent) {
        let mut state = self.state.lock().unwrap();
        if state.held_at.is_some_and(|at| sent.at >= at) {
            (state.refusals, state.held_at) = (0, None);
            state.held = sent.at;
            self.room.notify_one();
        }
        if sent.window == state.window && (!state.taken || sent.at < state.opened) {
            (state.taken, state.opened) = (true, sent.at);
        }
    }

    /// The part didn't get through: its bytes are free again.
    pub(crate) fn lost(&self, sent: Sent) {
        self.state.lock().unwrap().free(sent);
        self.room.notify_one();
    }

    /// Telegram refused the part for the quota. No part goes for a moment, longer each time they are refused again:
    /// another client of the account may have used the window up. `least` is how long at least,
    /// up to [`LONGEST_HOLD`].
    pub(crate) fn refused(&self, sent: Sent, least: Duration) {
        let mut state = self.state.lock().unwrap();
        if !self.user {
            state.free(sent);
        }
        let now = Instant::now();
        if state.held_at.is_none_or(|at| sent.at >= at) {
            state.held = now + state.hold();
            state.refusals += 1;
            state.held_at = Some(now);
        }
        if !least.is_zero() {
            state.held = state.held.max(now + least.min(LONGEST_HOLD));
            state.held_at = Some(now);
        }
        drop(state);
        self.room.notify_one();
    }
}

impl State {
    /// Gives back the bytes of a part that didn't get through.
    fn free(&mut self, sent: Sent) {
        if sent.window == self.window {
            self.used = self.used.saturating_sub(sent.bytes);
        }
    }

    /// How long no part goes after the refusals so far.
    fn hold(&self) -> Duration {
        (FIRST_HOLD * 2u32.pow(self.refusals.min(6))).min(Duration::from_secs(1))
    }

    /// Counts a part that goes now, or gives when to try again.
    fn take(&mut self, bytes: u64, now: Instant) -> Result<Sent, Instant> {
        let over = self.opened + WINDOW + EDGE;
        if now >= over {
            // Until its first part is taken, when this window opened is what this side makes of it.
            (self.window, self.opened, self.taken, self.used) = (self.window + 1, now, false, 0);
            // Nothing to catch up with: parts sent at once would all come too early if one does.
            self.next = now;
        }
        let mut until = self.next.max(self.held);
        if self.used > 0 && self.used + bytes > QUOTA {
            until = until.max(over);
        }
        if now < until {
            return Err(until);
        }
        if self.used == 0 && !self.taken {
            self.opened = now;
        }
        if self.refusals > 1 {
            // Refused again: a single part finds out whether they go through, and the others wait for its answer.
            self.held = now + self.hold();
        }
        let time = Duration::from_nanos(bytes.saturating_mul(1_000_000_000) / BURST);
        // A late part's time isn't lost: the ones after it catch up, a few at once.
        self.next = self.next.max(now.checked_sub(time * CATCH_UP).unwrap_or(now)) + time;
        self.used += bytes;
        Ok(Sent { window: self.window, at: now, bytes })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    const PART: u64 = 512 << 10;

    /// Telegram's side: parts of one bot, 100 MiB in each 5 s from the first one taken.
    struct Server {
        /// When the window ends, and what it still takes.
        window: Mutex<(Instant, u64)>,
        taken: Mutex<Vec<(Instant, bool)>>,
    }

    impl Server {
        fn new() -> Arc<Server> {
            Arc::new(Server { window: Mutex::new((Instant::now(), 0)), taken: Mutex::default() })
        }

        fn take(&self, bytes: u64) -> bool {
            let (now, mut window) = (Instant::now(), self.window.lock().unwrap());
            if now >= window.0 {
                *window = (now + WINDOW, QUOTA);
            }
            let ok = window.1 >= bytes;
            if ok {
                window.1 -= bytes;
            }
            self.taken.lock().unwrap().push((now, ok));
            ok
        }

        fn refusals(&self) -> usize {
            self.taken.lock().unwrap().iter().filter(|(_, ok)| !ok).count()
        }
    }

    /// Sends `parts` parts with 16 workers through `quota`, each `trip(k)` on its way there and 20 ms back.
    async fn transfer(quota: &Arc<Quota>, server: &Arc<Server>, parts: u64, trip: fn(u64) -> u64) {
        let next = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let workers = (0..16).map(|_| {
            let (quota, server, next) = (quota.clone(), server.clone(), next.clone());
            tokio::spawn(async move {
                while next.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < parts {
                    loop {
                        let sent = quota.pace(PART).await;
                        let k = server.taken.lock().unwrap().len() as u64;
                        tokio::time::sleep(Duration::from_millis(trip(k))).await;
                        let ok = server.take(PART);
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        if ok {
                            quota.taken(sent);
                            break;
                        }
                        quota.refused(sent, Duration::ZERO);
                    }
                }
            })
        });
        for worker in workers.collect::<Vec<_>>() {
            worker.await.unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_large_transfer_fills_every_window_and_ends_early_in_the_last_one() {
        // The first part takes long, as on a connection just opened, and the others differ, so the next window's first
        // parts come too early.
        for trip in [(|_| 30) as fn(u64) -> u64, |k| if k == 0 { 170 } else { 30 + k * 7 % 23 }] {
            let (quota, server, start) = (Arc::new(Quota::new(false)), Server::new(), Instant::now());
            transfer(&quota, &server, 1000, trip).await;
            // 5 windows of 200 parts: four whole ones, and the last at 28 MiB/s, 3.6 s.
            let took = start.elapsed();
            assert!(took < Duration::from_millis(20_000 + 3_572 + 450), "{took:?}");
            assert!(server.refusals() < 40, "{} refusals", server.refusals());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_part_refused_early_goes_again_in_the_same_window() {
        let quota = Quota::new(false);
        let mut sent = Vec::new();
        for _ in 0..200 {
            sent.push(quota.pace(PART).await);
        }
        sent[..199].iter().for_each(|&part| quota.taken(part));
        // The window is spent, so the next part waits for its end, until one of its parts turns out refused.
        let next = quota.pace(PART);
        let refused = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            quota.refused(sent[199], Duration::ZERO);
        };
        let start = Instant::now();
        tokio::join!(next, refused);
        assert_eq!(start.elapsed(), Duration::from_millis(50) + FIRST_HOLD);
    }

    #[tokio::test(start_paused = true)]
    async fn a_quota_used_up_elsewhere_is_asked_about_less_and_less() {
        let (quota, server) = (Arc::new(Quota::new(false)), Server::new());
        // Another client of the bot has the window.
        *server.window.lock().unwrap() = (Instant::now() + WINDOW, 0);
        let start = Instant::now();
        transfer(&quota, &server, 16, |_| 30).await;
        assert!((WINDOW..WINDOW + Duration::from_millis(1700)).contains(&start.elapsed()), "{:?}", start.elapsed());
        assert!(server.refusals() < 40, "{} refusals", server.refusals());
    }

    #[tokio::test(start_paused = true)]
    async fn a_user_accounts_refused_parts_stay_counted() {
        let (quota, start) = (Quota::new(true), Instant::now());
        for k in 0..200 {
            let sent = quota.pace(PART).await;
            if k == 0 { quota.refused(sent, Duration::ZERO) } else { quota.taken(sent) }
        }
        quota.pace(PART).await;
        assert!(start.elapsed() >= WINDOW, "{:?}", start.elapsed());
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_wait_holds_every_part_also_after_a_short_refusal() {
        for (least, held) in [(9, 9), (3600, 15)] {
            let quota = Quota::new(true);
            let sent = [quota.pace(PART).await, quota.pace(PART).await];
            tokio::time::advance(Duration::from_millis(1)).await;
            quota.refused(sent[0], Duration::ZERO);
            let third = quota.pace(PART).await;
            tokio::time::advance(Duration::from_millis(1)).await;
            let start = Instant::now();
            quota.refused(sent[1], Duration::from_secs(least));
            // The answer to a part from before the wait doesn't end it.
            quota.taken(third);
            quota.pace(PART).await;
            assert_eq!(start.elapsed(), Duration::from_secs(held));
        }
    }
}
