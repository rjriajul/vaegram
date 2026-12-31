//! How many connections a file transfer spreads its parts over, and how fast it may send them.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{Semaphore, SemaphorePermit, oneshot};
use tokio::time::Instant;

use super::quota::{LONGEST_WAIT, Quota, Sent};
use crate::errors::{Error, Result};

/// The most connections one transfer opens: what Premium accounts already got, and the most measured.
pub(crate) const MAX_CONNECTIONS: usize = 8;

/// A transfer of this many bytes or more is paced, unless the account has Premium, and one by a bot gets the bot shape
/// and one getFile per connection.
pub(crate) const LARGE: u64 = 8 << 20;

// Bots, measured 2026-11-14 with one bot from one server 61 ms from DC5, 7 runs of 500 MiB and one of 2,000 MiB:
// 8 connections paced to 20 MiB/s down, one getFile out on each, and 19.5 MiB/s up, two parts out on each, gave a
// median 19.88 MB/s down and 20.14 up with 0-3 and 0-7 FLOOD_WAITs a run, against 17.65 and 17.79 (28-45 upload
// FLOOD_WAITs) on 4 unpaced; the 2,000 MiB run went at 20.25 and 20.37. Pacing at 40 parts a second gives the same
// 20 MiB/s. Nothing is measured on other DCs, nor for several processes on one bot token: the pace is per
// client and per DC. Those are sustained transfers, and nothing shows a short burst floods, so a bot's transfer
// under LARGE goes unpaced on a user's 4 connections, see SMALL_BOT, and doesn't wait for 8 handshakes before its
// first byte. So does a download of unknown size, which is anything fetched by file_id, a large file too, and chat
// photos: as before, its chunks go one at a time on one connection, and a pace or a gate would only queue many of
// them behind each other. What is measured for user accounts is at USER and USER_UPLOAD_SPREAD.
const BOT: Shapes = Shapes { download: Shape::new(8, 1), upload: Shape::new(8, 2) };
// Measured again 2026-12-30 with one bot on DC1, a fresh GitHub-hosted runner for each run of 2,000 MiB: 20 MiB/s both
// ways gave 20.87 and 20.62 MB/s down and 20.60 and 20.47 up with 40-45 FLOOD_WAITs a run, against 16.94 and 17.11
// down and 17.10 and 15.70 up with 1,331-1,401 unpaced. A bucket that holds more than one part didn't help: 5, 10 and
// 20 MiB of it down gave 20.63, 17.62 and 17.75 MB/s.
// Since 2026-12-31 the default follows the windows Telegram counts in, see quota.rs, for a user account without Premium
// too: one on DC1 had the same 100 MiB taken in each.
// A user account without Premium: 4 MiB of 512 KiB chunks on 4 connections down, two on each, so a connection always
// has its next chunk asked for while one arrives. Measured 2026-10-28 from one server 180-230 ms from DC5, 5 runs of
// 50 MiB each: a median 10.66 MB/s against 6.76 with one chunk on each connection, with no FLOOD_WAIT in any run.
// Nothing is measured on a shorter path or over a larger file. 4 MiB of 512 KiB parts on 4 up.
const USER: Shapes = Shapes { download: Shape::new(4, 2), upload: Shape::new(4, 2) };
// What a user account without Premium uploads a LARGE file on in place of USER's 4 connections, unless it is in DC 2
// or DC 4 or the builder set the connections: the same 4 MiB of parts, one on each of 8. Telegram's own client
// library uploads that way, 4 MiB at a time over 8 connections, and over 4 to those two DCs without Premium. DC5
// took 1 MiB at a time on each connection, and a connection that lost packets sent less than that for a while, so
// the parts get through sooner on more connections. Measured 2026-10-28 with one account from one server 225 ms
// from DC5, 6 uploads of 256 MiB on each: a median 16.04 MB/s on 8 connections against 13.61 on 4, with no FLOOD_WAIT
// on either. Nothing is measured on other DCs. More connections don't always carry more: on 2026-10-29, from a
// GitHub-hosted runner, one 2,000 MiB run on 4 connections went at 15.77 MB/s and one with 24 parts on 12
// connections at 15.75, both about 30 parts a second.
const USER_UPLOAD_SPREAD: Shape = Shape::new(8, 1);
// A bot's transfer under LARGE: a user's, but with one chunk on each connection down as before, since more than one
// getFile on a connection is what drew a bot's FLOOD_WAITs in the sustained runs above.
const SMALL_BOT: Shapes = Shapes { download: Shape::new(4, 1), upload: Shape::new(4, 2) };
// A download from a CDN without Premium keeps one chunk on each of 4 connections: nothing is measured there.
const CDN: Shape = Shape::new(4, 1);
// The server throttles Premium transfers less: 16 MiB down and 4 MiB up, on 8 connections each.
const PREMIUM: Shapes = Shapes { download: Shape::new(8, 4), upload: Shape::new(8, 1) };

/// The way a file part goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Direction {
    Download,
    Upload,
}

/// How a transfer spreads its parts: over `connections` connections, `per_connection` parts in flight on each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Shape {
    pub(crate) connections: usize,
    pub(crate) per_connection: usize,
}

impl Shape {
    const fn new(connections: usize, per_connection: usize) -> Shape {
        Shape { connections, per_connection }
    }

    /// The bytes the transfer keeps in flight, in parts of `part_size`.
    pub(crate) fn in_flight(self, part_size: u64) -> u64 {
        (self.connections * self.per_connection) as u64 * part_size
    }
}

struct Shapes {
    download: Shape,
    upload: Shape,
}

/// How fast parts go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rate {
    /// Bytes a second, evenly.
    Even(u64),
    /// Telegram's quota windows, a user account's or a bot's; see [`Quota`].
    Windows { user: bool },
}

/// How one transfer goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    pub(crate) shape: Shape,
    /// Shared with every transfer to the same DC in the same direction; `None` for unpaced.
    pub(crate) rate: Option<Rate>,
    /// Whether each upload.getFile holds its connection's [`Gate`] while it's out.
    pub(crate) gated: bool,
}

/// One direction's builder overrides; `None` keeps the account's default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Lane {
    pub(crate) connections: Option<usize>,
    pub(crate) max_bytes_per_sec: Option<Option<u64>>,
}

/// The transfer options set on the builder.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TransferSettings {
    pub(crate) download: Lane,
    pub(crate) upload: Lane,
}

impl TransferSettings {
    pub(crate) fn validate(&self) -> Result<()> {
        for lane in [self.download, self.upload] {
            if lane.connections.is_some_and(|n| !(1..=MAX_CONNECTIONS).contains(&n)) {
                return Err(Error::InvalidArgument("transfer connections must be 1 to 8"));
            }
            if lane.max_bytes_per_sec == Some(Some(0)) {
                return Err(Error::InvalidArgument("max bytes per second must be above 0"));
            }
        }
        Ok(())
    }

    fn lane(&self, direction: Direction) -> Lane {
        match direction {
            Direction::Download => self.download,
            Direction::Upload => self.upload,
        }
    }

    /// How a transfer of `bytes` in `direction` goes for a bot or a user account with or without Premium; `None`
    /// bytes, as for a download of unknown size, count as small. Only large transfers are paced. `home` is the
    /// account's own DC, where its uploads go.
    pub(crate) fn plan(&self, direction: Direction, bot: bool, premium: bool, bytes: Option<u64>, home: i32) -> Plan {
        let large = bytes.is_some_and(|bytes| bytes >= LARGE);
        let spread = large && direction == Direction::Upload && self.spreads_upload(bot, premium, home);
        let shape = if spread { USER_UPLOAD_SPREAD } else { self.shape(direction, bot, large, premium) };
        let rate = if large { self.rate(direction, bot, premium) } else { None };
        Plan { shape, rate, gated: bot && large && direction == Direction::Download }
    }

    /// Whether a large upload goes as USER_UPLOAD_SPREAD: a user account's without Premium, to a DC other than 2 and
    /// 4, when the builder set no upload connections.
    fn spreads_upload(&self, bot: bool, premium: bool, home: i32) -> bool {
        !bot && !premium && !matches!(home, 2 | 4) && self.upload.connections.is_none()
    }

    /// The shape a download from a CDN gets, whatever the account: nothing is measured there. Without the builder's
    /// download connections, the 4 connections it had before, 8 with Premium.
    pub(crate) fn cdn_shape(&self, premium: bool) -> Shape {
        self.sized(Direction::Download, if premium { PREMIUM.download } else { CDN })
    }

    fn shape(&self, direction: Direction, bot: bool, large: bool, premium: bool) -> Shape {
        let shapes = match (bot, large, premium) {
            (true, true, _) => &BOT,
            (true, false, _) => &SMALL_BOT,
            (false, _, true) => &PREMIUM,
            (false, _, false) => &USER,
        };
        let shape = match direction {
            Direction::Download => shapes.download,
            Direction::Upload => shapes.upload,
        };
        self.sized(direction, shape)
    }

    /// `shape` on the builder's connections for `direction`, when it sets them.
    fn sized(&self, direction: Direction, shape: Shape) -> Shape {
        Shape { connections: self.lane(direction).connections.unwrap_or(shape.connections), ..shape }
    }

    /// With Premium the quota isn't measured, so such an account isn't paced.
    fn rate(&self, direction: Direction, bot: bool, premium: bool) -> Option<Rate> {
        match self.lane(direction).max_bytes_per_sec {
            Some(cap) => cap.map(Rate::Even),
            None => (!premium).then_some(Rate::Windows { user: !bot }),
        }
    }
}

/// How one part waits its turn before each send: on `pacer` for its `bytes`, and on its connection's [`Gate`]
/// when `gated`.
#[derive(Clone, Copy, Default)]
pub(crate) struct Pace<'a> {
    pub(crate) pacer: Option<&'a Arc<Pacer>>,
    pub(crate) bytes: u64,
    pub(crate) gated: bool,
}

/// Lets one gated upload.getFile out on a connection at a time, whichever download it's for: the bot shape has
/// one in flight on each, and more drew 27-78 getFile FLOOD_WAITs per 500 MiB at any pace.
pub(crate) struct Gate(Semaphore);

impl Default for Gate {
    fn default() -> Gate {
        Gate(Semaphore::new(1))
    }
}

impl Gate {
    pub(crate) async fn enter(&self) -> SemaphorePermit<'_> {
        // Nothing closes the semaphore, so acquiring only ever waits.
        self.0.acquire().await.expect("the gate is never closed")
    }
}

/// What a pacer lets through at once: one 512 KiB part, the download chunk and the upload part both.
const BURST: u64 = 512 << 10;

/// Gives the parts one client sends in one direction to one DC their turns.
pub(crate) enum Pacer {
    Even(Even),
    Windows(Quota),
}

impl Pacer {
    pub(crate) fn new(rate: Rate) -> Pacer {
        match rate {
            Rate::Even(rate) => Pacer::Even(Even::new(rate)),
            Rate::Windows { user } => Pacer::Windows(Quota::new(user)),
        }
    }

    /// Returns once a part of `bytes` may go, with its place in the quota's window when there is one.
    pub(crate) async fn pace(&self, bytes: u64) -> Option<Sent> {
        match self {
            Pacer::Even(even) => {
                even.pace(bytes).await;
                None
            }
            Pacer::Windows(quota) => Some(quota.pace(bytes).await),
        }
    }

    /// [`pace`](Self::pace) for a part its transfer sends itself. The turn at the quota is waited for on a task of its
    /// own: nothing polls a stream's parts while its reader is away, and one holding the turn then would stop every
    /// other large transfer.
    pub(crate) async fn pace_apart(self: &Arc<Self>, bytes: u64) -> Option<Sent> {
        if let Pacer::Even(even) = &**self {
            even.pace(bytes).await;
            return None;
        }
        let pacer = self.clone();
        let (mut done, place) = oneshot::channel();
        tokio::spawn(async move {
            let place = tokio::select! {
                place = pacer.pace(bytes) => place,
                () = done.closed() => return,
            };
            // Given up on just now, it leaves its place to another part.
            if let (Err(Some(place)), Pacer::Windows(quota)) = (done.send(place), &*pacer) {
                quota.lost(place);
            }
        });
        place.await.ok().flatten()
    }

    /// What became of a part that went as `sent`. True when Telegram refused it for the window's quota: the pacer
    /// then says when it goes again, not the FLOOD_WAIT.
    pub(crate) fn settle<T>(&self, sent: Option<Sent>, result: &Result<T>) -> bool {
        let (Pacer::Windows(quota), Some(sent)) = (self, sent) else { return false };
        match result {
            Ok(_) => quota.taken(sent),
            Err(Error::Rpc(e))
                if (e.is("FLOOD_WAIT") || e.is("FLOOD_PREMIUM_WAIT"))
                    && e.flood_wait().is_some_and(|wait| wait <= LONGEST_WAIT) =>
            {
                quota.refused(sent, Duration::ZERO);
                return true;
            }
            Err(Error::Rpc(e)) if e.is("FLOOD_PREMIUM_WAIT") => {
                quota.refused(sent, e.flood_wait().unwrap_or_default());
            }
            Err(_) => quota.lost(sent),
        }
        false
    }
}

/// Spaces out the sends of the parts one client sends in one direction to one DC, so they go at `rate` bytes a
/// second: a token bucket that holds one part and starts full. An idle one lets a part through at once, and
/// small ones several, while parts that keep coming leave one part's time apart, not in bursts. Every send takes
/// its own bytes, a resend too.
pub(crate) struct Even {
    rate: u64,
    bucket: Mutex<Bucket>,
}

struct Bucket {
    // When the bucket is full again, given what the bookings so far took.
    full: Instant,
    // The bookings since the last one sent, oldest first, each with where it started taking.
    booked: VecDeque<Booking>,
    next_id: u64,
}

struct Booking {
    id: u64,
    from: Instant,
    state: State,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Waiting,
    Sent,
    Dropped,
}

impl Bucket {
    // Nothing up to a booking that went can be handed back any more.
    fn prune(&mut self) {
        if let Some(sent) = self.booked.iter().rposition(|b| b.state == State::Sent) {
            self.booked.drain(..=sent);
        }
    }
}

/// A booking still waiting for its turn; dropped before it came, it hands its bytes back.
struct Booked<'a> {
    pacer: &'a Even,
    id: u64,
    sent: bool,
}

impl Drop for Booked<'_> {
    fn drop(&mut self) {
        self.pacer.settle(self.id, if self.sent { State::Sent } else { State::Dropped });
    }
}

impl Even {
    pub(crate) fn new(rate: u64) -> Even {
        let bucket = Bucket { full: Instant::now(), booked: VecDeque::new(), next_id: 0 };
        Even { rate, bucket: Mutex::new(bucket) }
    }

    fn time(&self, bytes: u64) -> Duration {
        Duration::from_nanos(bytes.saturating_mul(1_000_000_000) / self.rate)
    }

    /// Returns once a part of `bytes` may go.
    ///
    /// Dropped while it waits, it gives its bytes back once every booking made after it was dropped too: the next
    /// booking then starts where the earliest of them did, which is never before the end of a booking still waiting
    /// or already sent, so no part ever goes sooner than the pace lets it, and none already waiting goes later. A
    /// dropped booking with a live one after it stays charged.
    pub(crate) async fn pace(&self, bytes: u64) {
        let now = Instant::now();
        let (id, wait) = {
            let mut bucket = self.bucket.lock().unwrap();
            let from = bucket.full.max(now);
            bucket.full = from + self.time(bytes);
            let wait = bucket.full.saturating_duration_since(now).saturating_sub(self.time(BURST));
            let id = bucket.next_id;
            bucket.next_id += 1;
            let state = if wait.is_zero() { State::Sent } else { State::Waiting };
            bucket.booked.push_back(Booking { id, from, state });
            bucket.prune();
            (id, wait)
        };
        if wait.is_zero() {
            return;
        }
        let mut booked = Booked { pacer: self, id, sent: false };
        tokio::time::sleep_until(now + wait).await;
        booked.sent = true;
    }

    fn settle(&self, id: u64, state: State) {
        let mut bucket = self.bucket.lock().unwrap();
        if let Some(booking) = bucket.booked.iter_mut().find(|b| b.id == id) {
            booking.state = state;
        }
        while let Some(from) = bucket.booked.back().filter(|b| b.state == State::Dropped).map(|b| b.from) {
            bucket.full = from;
            bucket.booked.pop_back();
        }
        bucket.prune();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::Instant;

    use super::{Direction, Even, LARGE, Lane, MAX_CONNECTIONS, Plan, Rate, Shape, TransferSettings};
    use crate::errors::Error;

    const PART: u64 = 512 << 10;

    fn plan(shape: Shape, rate: Option<Rate>, gated: bool) -> Plan {
        Plan { shape, rate, gated }
    }

    #[test]
    fn a_user_account_is_paced_without_premium_and_uploads_large_files_on_8_connections_off_dc_2_and_4() {
        let settings = TransferSettings::default();
        let user = |direction, premium, home| settings.plan(direction, false, premium, Some(LARGE), home);
        let windows = Some(Rate::Windows { user: true });
        for home in 1..=5 {
            assert_eq!(user(Direction::Download, false, home), plan(Shape::new(4, 2), windows, false));
            assert_eq!(user(Direction::Download, true, home), plan(Shape::new(8, 4), None, false));
            assert_eq!(user(Direction::Upload, true, home), plan(Shape::new(8, 1), None, false));
            let upload = if matches!(home, 2 | 4) { Shape::new(4, 2) } else { Shape::new(8, 1) };
            assert_eq!(user(Direction::Upload, false, home), plan(upload, windows, false));
            // 4 MiB of parts in flight wherever the account is.
            assert_eq!(upload.in_flight(PART), 4 << 20);
            // An upload under 8 MiB keeps the 4 connections.
            let small = settings.plan(Direction::Upload, false, false, Some(LARGE - 1), home);
            assert_eq!(small, plan(Shape::new(4, 2), None, false));
        }
        // The bytes in flight down: 4 MiB, 16 MiB with Premium.
        let in_flight = |premium| user(Direction::Download, premium, 2).shape.in_flight(PART);
        assert_eq!((in_flight(false), in_flight(true)), (4 << 20, 16 << 20));
        assert_eq!(settings.cdn_shape(false), Shape::new(4, 1));
        assert_eq!(settings.cdn_shape(true), Shape::new(8, 4));
    }

    #[test]
    fn a_bot_gets_8_connections_paced_from_8_mib() {
        let settings = TransferSettings::default();
        let bot = |direction, bytes| settings.plan(direction, true, false, bytes, 5);
        assert_eq!(
            bot(Direction::Download, Some(LARGE)),
            plan(Shape::new(8, 1), Some(Rate::Windows { user: false }), true)
        );
        assert_eq!(
            bot(Direction::Upload, Some(LARGE)),
            plan(Shape::new(8, 2), Some(Rate::Windows { user: false }), false)
        );
        // Under 8 MiB, or of unknown size, a bot's transfer goes unpaced on a user's 4 connections, with one chunk
        // on each down.
        for small in [Some(LARGE - 1), None] {
            assert_eq!(bot(Direction::Download, small), plan(Shape::new(4, 1), None, false));
            assert_eq!(bot(Direction::Upload, small), plan(Shape::new(4, 2), None, false));
        }
        assert_eq!(settings.cdn_shape(false), Shape::new(4, 1));
    }

    #[test]
    fn overrides_replace_the_defaults_and_bad_ones_are_refused() {
        let lane = |connections, rate| Lane { connections, max_bytes_per_sec: rate };
        let settings = TransferSettings { download: lane(Some(2), Some(None)), upload: lane(None, Some(Some(1000))) };
        assert!(settings.validate().is_ok());
        let large = |direction, bot, premium| settings.plan(direction, bot, premium, Some(LARGE), 2);
        assert_eq!(large(Direction::Download, true, false), plan(Shape::new(2, 1), None, true));
        assert_eq!(large(Direction::Download, false, true), plan(Shape::new(2, 4), None, false));
        // The builder's download connections reach a CDN's too.
        assert_eq!(settings.cdn_shape(true), Shape::new(2, 4));
        assert_eq!(large(Direction::Upload, true, false), plan(Shape::new(8, 2), Some(Rate::Even(1000)), false));
        assert_eq!(large(Direction::Upload, false, false), plan(Shape::new(4, 2), Some(Rate::Even(1000)), false));
        // The builder's upload connections carry 2 parts each for a user account in any DC.
        let three = TransferSettings { upload: lane(Some(3), None), ..settings };
        assert_eq!(three.plan(Direction::Upload, false, false, Some(LARGE), 5).shape, Shape::new(3, 2));
        // A small transfer isn't paced whatever the rate.
        assert_eq!(settings.plan(Direction::Upload, true, false, Some(1), 2).rate, None);

        for bad in [lane(Some(0), None), lane(Some(MAX_CONNECTIONS + 1), None), lane(None, Some(Some(0)))] {
            let download = TransferSettings { download: bad, ..settings };
            for settings in [download, TransferSettings { upload: bad, ..settings }] {
                assert!(matches!(settings.validate(), Err(Error::InvalidArgument(_))), "{settings:?}");
            }
        }
        assert!(TransferSettings { download: lane(Some(MAX_CONNECTIONS), None), ..settings }.validate().is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn parts_go_one_parts_time_apart_and_an_idle_pacer_lets_one_through() {
        // A part a second.
        let pacer = Even::new(PART);
        let start = Instant::now();
        for k in 0..3 {
            pacer.pace(PART).await;
            assert_eq!(start.elapsed(), Duration::from_secs(k));
        }
        // Idle for longer than a part takes: one part goes at once, not ten.
        tokio::time::sleep(Duration::from_secs(10)).await;
        let idle = Instant::now();
        pacer.pace(PART).await;
        assert_eq!(idle.elapsed(), Duration::ZERO);
        // A quarter part waits a quarter of a part's time, and the part after it a whole one more.
        pacer.pace(PART / 4).await;
        assert_eq!(idle.elapsed(), Duration::from_millis(250));
        pacer.pace(PART).await;
        assert_eq!(idle.elapsed(), Duration::from_millis(1250));
    }

    #[tokio::test(start_paused = true)]
    async fn small_parts_fill_one_part_before_waiting() {
        let pacer = Even::new(PART);
        let start = Instant::now();
        for _ in 0..4 {
            pacer.pace(PART / 4).await;
        }
        assert_eq!(start.elapsed(), Duration::ZERO);
        pacer.pace(PART / 4).await;
        assert_eq!(start.elapsed(), Duration::from_millis(250));
    }

    #[tokio::test(start_paused = true)]
    async fn parts_dropped_while_waiting_give_their_time_back() {
        let pacer = Even::new(PART);
        let start = Instant::now();
        // The first goes at once; the other three book 1, 2 and 3 s and are dropped, oldest first.
        let mut started: Vec<_> = (0..4).map(|_| Box::pin(pacer.pace(PART))).collect();
        for pace in &mut started {
            let _ = tokio::time::timeout(Duration::ZERO, pace.as_mut()).await;
        }
        drop(started);
        pacer.pace(PART).await;
        assert_eq!(start.elapsed(), Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_part_dropped_before_a_waiting_one_stays_charged() {
        let pacer = Even::new(PART);
        let start = Instant::now();
        pacer.pace(PART).await;
        let mut dropped = Box::pin(pacer.pace(PART));
        let _ = tokio::time::timeout(Duration::ZERO, dropped.as_mut()).await;
        let mut waiting = Box::pin(pacer.pace(PART));
        let _ = tokio::time::timeout(Duration::ZERO, waiting.as_mut()).await;
        drop(dropped);
        // The one booked after it keeps its turn at 2 s, and the next goes after that, not in the gap.
        waiting.await;
        assert_eq!(start.elapsed(), Duration::from_secs(2));
        pacer.pace(PART).await;
        assert_eq!(start.elapsed(), Duration::from_secs(3));
    }
}
