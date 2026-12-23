//! Runs the bot's jobs on time: every few minutes, every day at an hour, or once at a time a handler asked for.
//!
//! ```no_run
//! use std::time::Duration;
//!
//! use vaegram::plugins::{Jobs, Scheduler};
//! use vaegram::prelude::*;
//!
//! const OWNER: i64 = 42;
//!
//! async fn tea(msg: Message, Dep(jobs): Dep<Jobs>) -> Result<()> {
//!     jobs.after(Duration::from_secs(180), move |_| async move { msg.reply("The tea is ready.").await })?;
//!     Ok(())
//! }
//!
//! # async fn f(client: Client) -> Result<()> {
//! let scheduler = Scheduler::new()
//!     .every(Duration::from_secs(3600), "status", |client| async move {
//!         client.send_message(OWNER, "Still running.").await
//!     })
//!     // 9 in the morning at UTC+5:30.
//!     .daily("09:00", 330, "morning", |client| async move { client.send_message(OWNER, "Good morning!").await });
//! client.plugin(scheduler)?;
//! let mut router = Router::new();
//! router.message().handle(filters::command("tea"), tea);
//! client.include_router(router);
//! client.run().await
//! # }
//! ```
//!
//! Jobs run while [`run`](Client::run) does, each on a task of its own. When `run` returns, the jobs still running are
//! cancelled; when its future is dropped instead, as by a `timeout` around it, jobs go on until the runtime ends or
//! `run` is called again, so end it with [`stop`](Client::stop). A job still running when its next turn comes skips
//! that turn. After the computer slept, or its clock was moved forward, a job that missed its turns runs once, not
//! once for each.
//!
//! # Failing jobs
//!
//! A job that fails doesn't end the scheduler, and runs again at its next turn. Its `Err` goes to
//! [`on_error`](Client::on_error) with the kind [`UpdateKind::Start`], and a repeating job's is wrapped in a
//! [`JobError`] that names the job. A panic goes to [`on_event`](Client::on_event) as
//! [`ClientEvent::HandlerPanicked`](crate::enums::ClientEvent::HandlerPanicked), of the same kind.
//!
//! # What a restart loses
//!
//! Jobs live in memory. After a restart, an [`every`](Scheduler::every) job waits its whole interval again, a
//! [`daily`](Scheduler::daily) turn that passed meanwhile isn't made up for, and one-time jobs are gone. So keep
//! reminders people count on in the bot's own database, each with its time, and let one `every` job of half a minute
//! send those that are due and delete them.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep};

use super::{Plugin, Setup};
use crate::Client;
use crate::dispatcher::router::run_reported;
use crate::errors::{Error, Result};
use crate::handlers::{BoxFuture, Callback, UpdateKind, callback};

/// How many one-time jobs may wait or run at a time. The next one is refused: dropping an older one would lose it
/// without a word.
const MAX_ONE_TIME_JOBS: usize = 10_000;

/// The longest sleep towards a time on the clock. The clock can be set, and on some systems a sleep doesn't count the
/// time the computer slept, so it is read again at least this often.
const LOOK_AGAIN: Duration = Duration::from_secs(60);

/// Seconds in a day.
const DAY: u64 = 86_400;

/// Runs jobs on time. Add the repeating ones here and install it with [`Client::plugin`]; handlers add one-time jobs
/// through [`Jobs`]. The [module docs](self) have an example.
#[must_use = "a scheduler does nothing until it is installed with `client.plugin(..)`"]
pub struct Scheduler {
    repeating: Vec<Repeating>,
    jobs: Jobs,
    /// The first setting that can't work, for `install` to refuse.
    bad: Option<&'static str>,
}

impl fmt::Debug for Scheduler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.repeating.iter().map(|job| &*job.name).collect();
        f.debug_struct("Scheduler").field("repeating", &names).finish_non_exhaustive()
    }
}

impl Default for Scheduler {
    fn default() -> Self {
        Scheduler::new()
    }
}

impl Scheduler {
    /// A scheduler without repeating jobs, enough for the one-time jobs of [`Jobs`].
    pub fn new() -> Self {
        Scheduler::with_clock(SystemTime::now)
    }

    fn with_clock(clock: impl Fn() -> SystemTime + Send + Sync + 'static) -> Self {
        let shared = Shared {
            clock: Box::new(clock),
            waiting: Mutex::default(),
            added: Notify::new(),
            slots: Arc::new(Semaphore::new(MAX_ONE_TIME_JOBS)),
        };
        Scheduler { repeating: Vec::new(), jobs: Jobs(Arc::new(shared)), bad: None }
    }

    /// Runs `job` every `interval`, the first time one interval after `run` started. Turns keep that rhythm however
    /// long the job takes. `name` is what a [`JobError`] calls the job.
    pub fn every<F, Fut, R>(self, interval: Duration, name: impl Into<String>, job: F) -> Self
    where
        F: Fn(Client) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R>> + Send + 'static,
    {
        if interval.is_zero() {
            return self.refuse("a scheduled job's interval must be longer than zero");
        }
        self.repeat(Turns::Every(interval), name.into(), callback(job))
    }

    /// Runs `job` every day at `time`, written `"HH:MM"` from `"00:00"` to `"23:59"`, on a clock `utc_offset` minutes
    /// ahead of UTC: 330 for UTC+5:30, -180 for UTC-3, 0 for UTC itself. `name` is what a [`JobError`] calls the job.
    ///
    /// The offset is fixed, so daylight saving time isn't followed: where clocks change, the job runs an hour earlier
    /// or later by the local clock for part of the year.
    pub fn daily<F, Fut, R>(self, time: &str, utc_offset: i32, name: impl Into<String>, job: F) -> Self
    where
        F: Fn(Client) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R>> + Send + 'static,
    {
        let Some(minute) = minute_of_day(time) else {
            return self.refuse("a daily job's time must be written as HH:MM, from 00:00 to 23:59");
        };
        if !(-12 * 60..=14 * 60).contains(&utc_offset) {
            return self.refuse("a daily job's UTC offset is in minutes, from -720 to 840");
        }
        let minute = (minute - utc_offset).rem_euclid(24 * 60) as u64;
        self.repeat(Turns::Daily(minute * 60), name.into(), callback(job))
    }

    /// The handle to one-time jobs that handlers take as [`Dep<Jobs>`](crate::handlers::Dep), for code outside them.
    pub fn handle(&self) -> Jobs {
        self.jobs.clone()
    }

    fn repeat(mut self, turns: Turns, name: String, job: Callback<Client>) -> Self {
        self.repeating.push(Repeating { name: name.into(), turns, job });
        self
    }

    fn refuse(mut self, why: &'static str) -> Self {
        self.bad.get_or_insert(why);
        self
    }
}

impl Plugin for Scheduler {
    fn name(&self) -> &str {
        "scheduler"
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        let Scheduler { repeating, jobs, bad } = self;
        if let Some(bad) = bad {
            return Err(Error::InvalidArgument(bad));
        }
        setup.provide(jobs.clone());
        setup.background(move |client| work(client, repeating.clone(), jobs.clone()));
        Ok(())
    }
}

/// The `Err` of a repeating job, with the job's name. [`on_error`](Client::on_error) finds it with
/// `error.error.downcast_ref::<JobError>()`. A one-time job has no name, so its error arrives as it returned it.
#[derive(Debug)]
#[non_exhaustive]
pub struct JobError {
    /// The name the job was added with.
    pub job: String,
    /// What the job returned.
    pub error: Error,
}

impl fmt::Display for JobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the scheduled job {:?} failed: {}", self.job, self.error)
    }
}

impl std::error::Error for JobError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// Adds and cancels one-time jobs: handlers take it as [`Dep<Jobs>`](crate::handlers::Dep), other code gets it from
/// [`Scheduler::handle`]. Clones share the same jobs.
///
/// A job added while [`run`](Client::run) isn't going waits for it, and runs as `run` starts if its time has passed.
/// Jobs are only in memory: the [module docs](self#what-a-restart-loses) say what to do for those that must outlive
/// a restart. At most 10,000 can wait or run at a time.
#[derive(Clone)]
pub struct Jobs(Arc<Shared>);

impl fmt::Debug for Jobs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Jobs").finish_non_exhaustive()
    }
}

/// A one-time job, for [`Jobs::cancel`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct JobId(Due, u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Due {
    After(Instant),
    At(SystemTime),
}

struct Shared {
    clock: Box<dyn Fn() -> SystemTime + Send + Sync>,
    waiting: Mutex<Waiting>,
    /// Wakes `work` for a job that may be due before those it knows.
    added: Notify,
    /// One permit for each one-time job, held until the job ended.
    slots: Arc<Semaphore>,
}

/// The one-time jobs that haven't started, by time and then by number.
type Queue<T> = BTreeMap<(T, u64), OneTime>;

#[derive(Default)]
struct Waiting {
    after: Queue<Instant>,
    at: Queue<SystemTime>,
    last_id: u64,
}

struct OneTime {
    job: Box<dyn FnOnce(Client) -> BoxFuture + Send>,
    slot: OwnedSemaphorePermit,
}

impl Jobs {
    /// Runs `job` once, `delay` from now. On some systems the time the computer sleeps doesn't count; use
    /// [`at`](Self::at) for a time on the clock.
    ///
    /// Fails with `Error::InvalidArgument` when 10,000 one-time jobs are already waiting or running.
    pub fn after<F, Fut, R>(&self, delay: Duration, job: F) -> Result<JobId>
    where
        F: FnOnce(Client) -> Fut + Send + 'static,
        Fut: Future<Output = Result<R>> + Send + 'static,
    {
        let due = Instant::now().checked_add(delay).ok_or(Error::InvalidArgument("the job's delay is too long"))?;
        self.add(Due::After(due), job)
    }

    /// Runs `job` once, when the computer's clock reaches `time`, or at once if it already has.
    ///
    /// Fails with `Error::InvalidArgument` when 10,000 one-time jobs are already waiting or running.
    pub fn at<F, Fut, R>(&self, time: SystemTime, job: F) -> Result<JobId>
    where
        F: FnOnce(Client) -> Fut + Send + 'static,
        Fut: Future<Output = Result<R>> + Send + 'static,
    {
        self.add(Due::At(time), job)
    }

    /// Takes back a one-time job that hasn't started, and says whether it did: `false` means the job already started,
    /// which this doesn't stop, or was cancelled before.
    pub fn cancel(&self, id: JobId) -> bool {
        let JobId(due, id) = id;
        // Taken out of the lock before it drops: what the job holds may use this handle as it goes.
        let job = {
            let mut waiting = self.lock();
            match due {
                Due::After(due) => waiting.after.remove(&(due, id)),
                Due::At(due) => waiting.at.remove(&(due, id)),
            }
        };
        job.is_some()
    }

    fn add<F, Fut, R>(&self, due: Due, job: F) -> Result<JobId>
    where
        F: FnOnce(Client) -> Fut + Send + 'static,
        Fut: Future<Output = Result<R>> + Send + 'static,
    {
        let slot = self.0.slots.clone().try_acquire_owned();
        let slot = slot.map_err(|_| Error::InvalidArgument("the scheduler already has 10,000 one-time jobs"))?;
        let job = OneTime {
            job: Box::new(move |client: Client| {
                let future = job(client);
                Box::pin(async move { future.await.map(drop) }) as BoxFuture
            }),
            slot,
        };
        let mut waiting = self.lock();
        waiting.last_id += 1;
        let id = waiting.last_id;
        match due {
            Due::After(due) => waiting.after.insert((due, id), job),
            Due::At(due) => waiting.at.insert((due, id), job),
        };
        drop(waiting);
        self.0.added.notify_one();
        Ok(JobId(due, id))
    }

    /// Takes the jobs that are due, and says how long to wait before asking again; `None` when no job waits.
    fn take_due(&self) -> (Vec<OneTime>, Option<Duration>) {
        let (instant, time) = (Instant::now(), self.now());
        let mut due = Vec::new();
        let mut waiting = self.lock();
        let after = take_until(&mut waiting.after, instant, &mut due).map(|next| next - instant);
        let at = take_until(&mut waiting.at, time, &mut due)
            .map(|next| next.duration_since(time).unwrap_or_default().min(LOOK_AGAIN));
        (due, after.into_iter().chain(at).min())
    }

    fn now(&self) -> SystemTime {
        (self.0.clock)()
    }

    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.0.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Moves the jobs whose time is `now` or before it from `queue` to `due`; the time of the first one left.
fn take_until<T: Ord + Copy>(queue: &mut Queue<T>, now: T, due: &mut Vec<OneTime>) -> Option<T> {
    while let Some(first) = queue.first_entry() {
        let time = first.key().0;
        if time > now {
            return Some(time);
        }
        due.push(first.remove());
    }
    None
}

/// Runs every job for as long as it is polled; dropping it cancels those running.
async fn work(client: Client, repeating: Vec<Repeating>, jobs: Jobs) {
    let mut running = JoinSet::new();
    for job in repeating {
        running.spawn(job.keep_running(client.clone(), jobs.clone()));
    }
    loop {
        let (due, wait) = jobs.take_due();
        for OneTime { job, slot } in due {
            let client = client.clone();
            running.spawn(async move {
                run_reported(client.clone(), UpdateKind::Start, async move { job(client).await }).await;
                drop(slot);
            });
        }
        let next = async {
            match wait {
                Some(wait) => sleep(wait).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = next => {}
            () = jobs.0.added.notified() => {}
            // Only takes the finished task out of the set.
            Some(_) = running.join_next() => {}
        }
    }
}

#[derive(Clone)]
struct Repeating {
    name: Arc<str>,
    turns: Turns,
    job: Callback<Client>,
}

#[derive(Clone, Copy)]
enum Turns {
    Every(Duration),
    /// At this second of the UTC day.
    Daily(u64),
}

impl Repeating {
    /// Runs the job at each of its turns, one run after the other, so the turns that come during a run are skipped.
    async fn keep_running(self, client: Client, jobs: Jobs) {
        match self.turns {
            Turns::Every(interval) => {
                let start = Instant::now();
                loop {
                    sleep(until_next_turn(start.elapsed(), interval)).await;
                    self.run(&client).await;
                }
            }
            Turns::Daily(second) => {
                let mut due = next_daily(jobs.now(), second);
                loop {
                    let now = jobs.now();
                    match due.duration_since(now) {
                        // More than a day ahead: the clock was wrong when `due` was worked out, and was set back. The
                        // hour lets a clock corrected by a little keep `due`, or the job would run twice that day.
                        Ok(left) if left > Duration::from_secs(DAY + 3600) => due = next_daily(now, second),
                        Ok(left) if !left.is_zero() => sleep(left.min(LOOK_AGAIN)).await,
                        _ => {
                            self.run(&client).await;
                            due = next_daily(jobs.now().max(due), second);
                        }
                    }
                }
            }
        }
    }

    async fn run(&self, client: &Client) {
        let named = |error| Error::other(JobError { job: self.name.to_string(), error });
        let work = async { (self.job)(client.clone()).await.map_err(named) };
        run_reported(client.clone(), UpdateKind::Start, work).await;
    }
}

/// How long to wait for the next multiple of `interval`, `elapsed` after the first one was counted from.
fn until_next_turn(elapsed: Duration, interval: Duration) -> Duration {
    // The remainder is at most `elapsed`, which stays below the 584 years a `u64` of nanoseconds holds.
    interval - Duration::from_nanos((elapsed.as_nanos() % interval.as_nanos()) as u64)
}

/// The first time after `now` that is `second` seconds into a UTC day.
fn next_daily(now: SystemTime, second: u64) -> SystemTime {
    let now = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let today = now - now % DAY + second;
    UNIX_EPOCH + Duration::from_secs(if today > now { today } else { today + DAY })
}

/// The minute of the day `"HH:MM"` names.
fn minute_of_day(time: &str) -> Option<i32> {
    let number = |digits: &str, below: i32| {
        // `parse` alone would also take a sign.
        let plain = digits.len() == 2 && digits.bytes().all(|b| b.is_ascii_digit());
        digits.parse::<i32>().ok().filter(|n| plain && *n < below)
    };
    let (hour, minute) = time.split_once(':')?;
    Some(number(hour, 24)? * 60 + number(minute, 60)?)
}

/// What needs a clock the test sets; the rest is in `tests/plugin_scheduler.rs`.
#[cfg(test)]
mod tests {
    use std::future::{Ready, ready};
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    /// The day the tests start on, in seconds since 1970.
    const TODAY: u64 = 20_000 * DAY;
    const HOUR: u64 = 3600;

    /// A clock that reads `second` seconds into `TODAY` now and goes on with Tokio's time, and what sets it ahead.
    fn clock(second: u64) -> (Arc<AtomicU64>, impl Fn() -> SystemTime + Send + Sync + 'static) {
        let ahead = Arc::new(AtomicU64::new(0));
        let (start, added) = (Instant::now(), ahead.clone());
        let clock = move || {
            let seconds = TODAY + second + added.load(Ordering::Relaxed);
            UNIX_EPOCH + Duration::from_secs(seconds) + start.elapsed()
        };
        (ahead, clock)
    }

    /// The minutes of the test at which a job ran.
    type Runs = Arc<Mutex<Vec<u64>>>;

    fn noting(runs: Runs) -> impl Fn(Client) -> Ready<Result<()>> + Send + Sync + 'static {
        let start = Instant::now();
        move |_| {
            runs.lock().unwrap().push(start.elapsed().as_secs() / 60);
            ready(Ok(()))
        }
    }

    fn start(scheduler: Scheduler) {
        assert_eq!(scheduler.bad, None);
        let (client, _recorder) = Client::recording();
        tokio::spawn(work(client, scheduler.repeating, scheduler.jobs));
    }

    async fn minutes(minutes: u64) {
        sleep(Duration::from_secs(minutes * 60)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_daily_job_runs_once_a_day_across_midnight_and_by_its_offset() {
        let (_, clock) = clock(22 * HOUR + 30 * 60);
        let (utc, ahead, behind) = (Runs::default(), Runs::default(), Runs::default());
        start(
            Scheduler::with_clock(clock)
                .daily("00:15", 0, "utc", noting(utc.clone()))
                // 23:30 UTC, the day before.
                .daily("00:30", 60, "ahead", noting(ahead.clone()))
                // 01:00 UTC, the day after.
                .daily("22:00", -180, "behind", noting(behind.clone())),
        );
        minutes(26 * 60 + 45).await;
        assert_eq!(*utc.lock().unwrap(), [105, 105 + 1440]);
        assert_eq!(*ahead.lock().unwrap(), [60, 60 + 1440]);
        assert_eq!(*behind.lock().unwrap(), [150, 150 + 1440]);
    }

    #[tokio::test(start_paused = true)]
    async fn after_the_computer_slept_a_missed_job_runs_once() {
        let (ahead, clock) = clock(8 * HOUR);
        let (daily, once) = (Runs::default(), Runs::default());
        let scheduler = Scheduler::with_clock(clock).daily("09:00", 0, "daily", noting(daily.clone()));
        let at = UNIX_EPOCH + Duration::from_secs(TODAY + 9 * HOUR);
        scheduler.handle().at(at, noting(once.clone())).unwrap();
        start(scheduler);
        minutes(10).await;
        assert!(daily.lock().unwrap().is_empty() && once.lock().unwrap().is_empty());

        // Four turns of the daily job pass while Tokio's time stands still: it is 10:10, three days later.
        ahead.store(3 * DAY + 2 * HOUR, Ordering::Relaxed);
        minutes(2).await;
        assert_eq!((daily.lock().unwrap().len(), once.lock().unwrap().len()), (1, 1));
        minutes(23 * 60).await;
        assert_eq!(daily.lock().unwrap()[1..], [1380], "the next run isn't at 09:00");
        assert_eq!(once.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_clock_set_back_neither_loses_a_daily_job_nor_repeats_it() {
        let (ahead, clock) = clock(8 * HOUR);
        ahead.store(3650 * DAY, Ordering::Relaxed);
        let runs = Runs::default();
        start(Scheduler::with_clock(clock).daily("09:00", 0, "daily", noting(runs.clone())));
        minutes(10).await;
        // Ten years off, corrected to 08:11.
        ahead.store(60, Ordering::Relaxed);
        minutes(49).await;
        sleep(Duration::from_secs(30)).await;
        assert_eq!(*runs.lock().unwrap(), [59]);
        // From 09:00:30 back to 08:59:30: the turn at 09:00 comes again, but was taken.
        ahead.store(0, Ordering::Relaxed);
        minutes(120).await;
        assert_eq!(*runs.lock().unwrap(), [59]);
    }
}
