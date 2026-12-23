//! The scheduler plugin with paused time. What follows the computer's clock is tested in `src/plugins/scheduler.rs`,
//! where a test can set that clock.
#![cfg(feature = "plugins")]

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::{Instant, pause, resume, sleep, timeout};
use vaegram::enums::ClientEvent;
use vaegram::plugins::{JobError, Jobs, Scheduler};
use vaegram::prelude::*;
use vaegram::test::{TestMessage, TestUser};

/// The seconds of the test at which a job started.
#[derive(Clone)]
struct Runs(Instant, Arc<Mutex<Vec<u64>>>);

impl Runs {
    fn new() -> Self {
        Runs(Instant::now(), Arc::default())
    }

    fn note(&self) {
        self.1.lock().unwrap().push(self.0.elapsed().as_secs());
    }

    fn seconds(&self) -> Vec<u64> {
        self.1.lock().unwrap().clone()
    }
}

// `run` starts and stops in real time: it may wait on the storage's own thread, and a paused clock jumps to the next
// timer while every task waits, which would run jobs before their time.

/// Starts `run` and, once it started, pauses the clock.
async fn start(client: &Client) -> JoinHandle<Result<()>> {
    let started = Arc::new(Notify::new());
    let signal = started.clone();
    client.on_start(move |_| {
        signal.notify_one();
        async { Ok(()) }
    });
    let running = client.clone();
    let run = tokio::spawn(async move { running.run().await });
    timeout(Duration::from_secs(5), started.notified()).await.expect("run didn't start");
    pause();
    run
}

/// Lets the clock go on and waits for `run` to return.
async fn stop(client: &Client, run: JoinHandle<Result<()>>) {
    resume();
    client.stop();
    run.await.unwrap().unwrap();
}

async fn seconds(seconds: u64) {
    sleep(Duration::from_secs(seconds)).await;
}

#[tokio::test]
async fn an_interval_job_runs_at_every_turn_until_run_returns() {
    let (client, recorder) = Client::recording();
    // Known, so the job's send doesn't look the user up on the storage's thread.
    recorder.know_user(TestUser::new(7));
    let tick = |client: Client| async move { client.send_message(7, "tick").await };
    client.plugin(Scheduler::new().every(Duration::from_secs(10), "tick", tick)).unwrap();
    pause();
    seconds(30).await;
    assert!(recorder.sent_texts(7).is_empty(), "a job ran before run");

    resume();
    let run = start(&client).await;
    seconds(5).await;
    assert!(recorder.sent_texts(7).is_empty(), "a job ran before its first interval passed");
    seconds(30).await;
    assert_eq!(recorder.sent_texts(7), ["tick"; 3]);
    stop(&client, run).await;
    pause();
    seconds(60).await;
    assert_eq!(recorder.sent_texts(7), ["tick"; 3], "a job ran after run returned");
}

#[tokio::test]
async fn a_job_still_running_skips_its_turn_and_holds_up_no_other() {
    let (client, _recorder) = Client::recording();
    let (slow, quick) = (Runs::new(), Runs::new());
    let (slow_runs, quick_runs) = (slow.clone(), quick.clone());
    let scheduler = Scheduler::new()
        .every(Duration::from_secs(10), "slow", move |_| {
            slow_runs.note();
            async {
                seconds(25).await;
                Ok(())
            }
        })
        .every(Duration::from_secs(10), "quick", move |_| {
            quick_runs.note();
            async { Ok(()) }
        });
    client.plugin(scheduler).unwrap();
    let run = start(&client).await;
    seconds(75).await;
    assert_eq!(slow.seconds(), [10, 40, 70]);
    assert_eq!(quick.seconds(), [10, 20, 30, 40, 50, 60, 70]);
    stop(&client, run).await;
}

#[tokio::test]
async fn a_failing_job_is_reported_and_runs_again() {
    let (client, _recorder) = Client::recording();
    let errors = Arc::new(Mutex::new(Vec::new()));
    let panics = Arc::new(Mutex::new(Vec::new()));
    let (seen_errors, seen_panics) = (errors.clone(), panics.clone());
    client.on_error(move |error| {
        let failed = error.error.downcast_ref::<JobError>().map(|e| (e.job.clone(), e.error.to_string()));
        seen_errors.lock().unwrap().push(failed);
        async {}
    });
    client.on_event(move |event| {
        if let ClientEvent::HandlerPanicked { message, .. } = event {
            seen_panics.lock().unwrap().push(message);
        }
    });
    let runs = Arc::new(AtomicU32::new(0));
    let counted = runs.clone();
    let backup = move |_: Client| {
        let run = counted.fetch_add(1, Ordering::Relaxed);
        async move {
            match run {
                0 => Err(Error::other("disk full")),
                1 => panic!("bug"),
                _ => Ok(()),
            }
        }
    };
    client.plugin(Scheduler::new().every(Duration::from_secs(10), "backup", backup)).unwrap();
    let run = start(&client).await;
    seconds(35).await;
    assert_eq!(runs.load(Ordering::Relaxed), 3);
    assert_eq!(*errors.lock().unwrap(), [Some(("backup".to_owned(), "disk full".to_owned()))]);
    assert_eq!(*panics.lock().unwrap(), [Some("bug".to_owned())]);
    stop(&client, run).await;
}

async fn remind(msg: Message, Dep(jobs): Dep<Jobs>) -> Result<()> {
    let chat = msg.chat.id;
    let text = format!("reminder for {chat}");
    jobs.after(Duration::from_secs(60), move |client| async move { client.send_message(chat, text).await })?;
    Ok(())
}

#[tokio::test]
async fn a_handlers_one_time_job_runs_once_when_it_is_due() {
    let (client, recorder) = Client::recording();
    client.plugin(Scheduler::new()).unwrap();
    let mut router = Router::new();
    router.message().handle(filters::command("remind"), remind);
    client.include_router(router);
    let run = start(&client).await;
    seconds(1).await;
    recorder.feed(TestMessage::private(7, "/remind")).await;
    seconds(30).await;
    recorder.feed(TestMessage::private(8, "/remind")).await;
    seconds(29).await;
    assert!(recorder.sent_texts(7).is_empty());
    seconds(2).await;
    assert_eq!(recorder.sent_texts(7), ["reminder for 7"]);
    assert!(recorder.sent_texts(8).is_empty());
    seconds(120).await;
    assert_eq!(recorder.sent_texts(7), ["reminder for 7"]);
    assert_eq!(recorder.sent_texts(8), ["reminder for 8"]);
    stop(&client, run).await;
}

#[tokio::test]
async fn a_cancelled_job_never_runs_and_a_started_one_is_past_cancelling() {
    let (client, _recorder) = Client::recording();
    let scheduler = Scheduler::new();
    let jobs = scheduler.handle();
    client.plugin(scheduler).unwrap();
    let run = start(&client).await;
    let runs = Runs::new();
    let job = || {
        let runs = runs.clone();
        move |_: Client| async move {
            runs.note();
            Ok(())
        }
    };
    let cancelled = jobs.after(Duration::from_secs(20), job()).unwrap();
    let kept = jobs.after(Duration::from_secs(20), job()).unwrap();
    seconds(10).await;
    assert!(jobs.cancel(cancelled));
    assert!(!jobs.cancel(cancelled), "cancelled twice");
    seconds(20).await;
    assert_eq!(runs.seconds(), [20]);
    assert!(!jobs.cancel(kept), "cancelled after it ran");
    stop(&client, run).await;
}

#[tokio::test]
async fn when_run_returns_running_jobs_end_and_waiting_ones_wait_for_the_next_run() {
    let (client, _recorder) = Client::recording();
    let scheduler = Scheduler::new();
    let jobs = scheduler.handle();
    client.plugin(scheduler).unwrap();
    let alive = Arc::new(());
    let held = Arc::downgrade(&alive);
    let endless = move |_: Client| async move {
        let _alive = alive;
        std::future::pending::<()>().await;
        Ok(())
    };
    jobs.after(Duration::from_secs(1), endless).unwrap();
    let runs = Runs::new();
    let noted = runs.clone();
    let later = move |_: Client| async move {
        noted.note();
        Ok(())
    };
    jobs.after(Duration::from_secs(20), later).unwrap();

    let run = start(&client).await;
    seconds(10).await;
    assert_eq!(held.strong_count(), 1);
    stop(&client, run).await;
    pause();
    seconds(20).await;
    assert_eq!(held.strong_count(), 0, "a job outlived run");
    assert!(runs.seconds().is_empty(), "a job ran after run returned");

    resume();
    let run = start(&client).await;
    seconds(5).await;
    assert_eq!(runs.seconds(), [30]);
    stop(&client, run).await;
}

#[tokio::test(start_paused = true)]
async fn one_time_jobs_are_bounded_and_cancelling_makes_room() {
    let jobs = Scheduler::new().handle();
    let add = || jobs.after(Duration::from_secs(60), |_| async { Ok(()) });
    let first = add().unwrap();
    while let Ok(_id) = add() {}
    assert!(matches!(add(), Err(Error::InvalidArgument(_))));
    assert!(jobs.cancel(first));
    add().unwrap();
}

#[tokio::test]
async fn settings_that_cannot_work_are_refused() {
    let (client, _recorder) = Client::recording();
    let job = |_: Client| async { Ok(()) };
    let refused = |scheduler: Scheduler| matches!(client.plugin(scheduler), Err(Error::InvalidArgument(_)));
    assert!(refused(Scheduler::new().every(Duration::ZERO, "zero", job)));
    for time in ["", "9", "9:00", "0900", "24:00", "12:60", "+9:00", "09:00:00", "ab:cd", "é:00"] {
        assert!(refused(Scheduler::new().daily(time, 0, "time", job)), "{time:?} was taken");
    }
    // Seconds in place of minutes, and the far ends.
    for offset in [19_800, -721, 841, i32::MIN, i32::MAX] {
        assert!(refused(Scheduler::new().daily("09:00", offset, "offset", job)), "{offset} was taken");
    }
    // Nothing of the refused ones stayed, so the name is still free.
    client.plugin(Scheduler::new().daily("23:59", 840, "fine", job).daily("00:00", -720, "fine", job)).unwrap();
}
