//! `ErrorReports`: what the owner gets for a handler's errors and panics.
#![cfg(feature = "plugins")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use vaegram::enums::ClientEvent;
use vaegram::plugins::{ErrorReports, Plugin, Setup};
use vaegram::prelude::*;
use vaegram::test::{CallRecorder, Reply, TestMessage};
use vaegram::{Error, RpcError};

const OWNER: i64 = 7;

/// A bot whose every message handler fails with the message's text as the error.
fn failing(client: &Client) {
    client.on_message(filters::all(), |m: Message| async move { Err::<(), _>(Error::other(m.text().to_owned())) });
}

/// The reports the owner was sent, once `count` of them went out and any beyond it had time to. In real time: a send
/// waits on the storage's own thread, which a paused clock runs ahead of.
async fn reports(recorder: &CallRecorder, count: usize) -> Vec<String> {
    tokio::time::timeout(Duration::from_secs(10), async {
        while recorder.sent_texts(OWNER).len() < count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("too few reports");
    tokio::time::sleep(Duration::from_millis(200)).await;
    recorder.sent_texts(OWNER)
}

/// Moves the clock past a window of the plugin's.
async fn later(time: Duration) {
    tokio::time::pause();
    tokio::time::advance(time).await;
    tokio::time::resume();
}

#[tokio::test]
async fn equal_errors_make_one_report_and_the_next_one_counts_them() {
    let (client, recorder) = Client::recording();
    client.plugin(ErrorReports::to(OWNER)).unwrap();
    failing(&client);
    let errors = Arc::new(Mutex::new(Vec::new()));
    let seen = errors.clone();
    client.on_error(move |error| {
        seen.lock().unwrap().push(error.error.to_string());
        async {}
    });

    for n in 1..=5 {
        recorder.feed(TestMessage::private(42, format!("row {n} is gone"))).await;
    }
    let first = reports(&recorder, 1).await;
    assert_eq!(first.len(), 1, "{first:?}");
    assert!(first[0].contains("chat: 42") && first[0].contains("error: row 1 is gone"), "{first:?}");
    assert_eq!(errors.lock().unwrap().len(), 5);
    assert_eq!(errors.lock().unwrap()[4], "row 5 is gone");

    later(Duration::from_secs(10 * 60)).await;
    recorder.feed(TestMessage::private(42, "row 6 is gone")).await;
    let both = reports(&recorder, 2).await;
    assert_eq!(both.len(), 2, "{both:?}");
    assert!(both[1].contains("Repeats since the last report: 4"), "{both:?}");
}

#[tokio::test]
async fn a_report_that_fails_makes_no_other_report() {
    let (client, script) = Client::scripted();
    script.auto_reply(true);
    script.on_call("messages.sendMessage", |_| Reply::from(RpcError::new(403, "CHAT_WRITE_FORBIDDEN", None)));
    client.plugin(ErrorReports::to(OWNER)).unwrap();
    failing(&client);
    let events = Arc::new(Mutex::new(0));
    let seen = events.clone();
    client.on_event(move |event| {
        if matches!(event, ClientEvent::HandlerFailed { .. }) {
            *seen.lock().unwrap() += 1;
        }
    });

    // In the owner's own chat, where a loop would be closest.
    script.feed(TestMessage::private(OWNER, "boom")).await;
    assert_eq!(reports(script.recorder(), 1).await.len(), 1);
    assert_eq!(*events.lock().unwrap(), 1);
}

#[tokio::test]
async fn a_panic_is_reported_to_the_owner_and_still_to_on_event() {
    let (client, recorder) = Client::recording();
    client.plugin(ErrorReports::to(OWNER)).unwrap();
    client.on_message(filters::all(), |m: Message| async move {
        assert!(m.text().is_empty(), "the handler broke");
        Ok(())
    });
    let panics = Arc::new(Mutex::new(0));
    let seen = panics.clone();
    client.on_event(move |event| {
        if matches!(event, ClientEvent::HandlerPanicked { .. }) {
            *seen.lock().unwrap() += 1;
        }
    });

    recorder.feed(TestMessage::private(42, "hi")).await;
    let reports = reports(&recorder, 1).await;
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(reports[0].contains("the handler broke"), "{reports:?}");
    assert_eq!(*panics.lock().unwrap(), 1);
}

#[tokio::test]
async fn an_error_is_reported_once_with_and_without_on_error() {
    for on_error in [false, true] {
        let (client, recorder) = Client::recording();
        // No window, so a second look at the same error would be a second report.
        client.plugin(ErrorReports::to(OWNER).repeat_after(Duration::ZERO)).unwrap();
        failing(&client);
        if on_error {
            client.on_error(|_| async {});
        }
        recorder.feed(TestMessage::private(42, "broken")).await;
        assert_eq!(reports(&recorder, 1).await.len(), 1, "on_error: {on_error}");
    }
}

/// A plugin whose work for unhandled updates fails.
struct Unlucky;

impl Plugin for Unlucky {
    fn name(&self) -> &str {
        "unlucky"
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        setup.on_unhandled(filters::all(), |_| async { Err::<(), _>(Error::other("nobody took it")) });
        Ok(())
    }
}

#[tokio::test]
async fn an_error_of_a_plugins_unhandled_work_arrives() {
    let (client, recorder) = Client::recording();
    client.plugin(ErrorReports::to(OWNER)).unwrap();
    client.plugin(Unlucky).unwrap();
    client.on_error(|_| async {});
    recorder.feed(TestMessage::private(42, "hi")).await;
    let reports = reports(&recorder, 1).await;
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(reports[0].contains("nobody took it"), "{reports:?}");
}

#[tokio::test]
async fn a_failing_start_hook_is_reported() {
    let (client, recorder) = Client::recording();
    client.plugin(ErrorReports::to(OWNER)).unwrap();
    client.on_start(|_| async { Err::<(), _>(Error::other("no database")) });
    let running = client.clone();
    let run = tokio::spawn(async move { running.run().await });
    let reports = reports(&recorder, 1).await;
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(reports[0].contains("no database"), "{reports:?}");
    client.stop();
    run.await.unwrap().unwrap();
}

#[tokio::test]
async fn errors_over_the_hourly_limit_are_counted_in_a_later_report() {
    let (client, recorder) = Client::recording();
    client.plugin(ErrorReports::to(OWNER)).unwrap();
    failing(&client);

    for letter in 'a'..='y' {
        recorder.feed(TestMessage::private(42, format!("error {letter}"))).await;
    }
    assert_eq!(reports(&recorder, 20).await.len(), 20);

    later(Duration::from_secs(60 * 60)).await;
    recorder.feed(TestMessage::private(42, "error z")).await;
    let reports = reports(&recorder, 21).await;
    assert_eq!(reports.len(), 21);
    assert!(reports[20].contains("over the hourly limit: 5"), "{}", reports[20]);
}

#[tokio::test]
async fn blocked_and_ignored_errors_are_not_reported() {
    let (client, recorder) = Client::recording();
    client.plugin(ErrorReports::to(OWNER).ignore(|error| error.to_string() == "expected")).unwrap();
    client.on_message(filters::all(), |m: Message| async move {
        Err::<(), _>(match m.text() {
            "blocked" => Error::from(RpcError::new(400, "USER_IS_BLOCKED", None)),
            text => Error::other(text.to_owned()),
        })
    });

    recorder.feed(TestMessage::private(42, "blocked")).await;
    recorder.feed(TestMessage::private(42, "expected")).await;
    assert!(reports(&recorder, 0).await.is_empty());
}

#[tokio::test]
async fn the_users_text_is_sent_only_when_asked_for_and_a_long_report_fits_one_message() {
    for include in [false, true] {
        let (client, recorder) = Client::recording();
        let plugin = ErrorReports::to(OWNER);
        client.plugin(if include { plugin.include_text() } else { plugin }).unwrap();
        client.on_message(filters::all(), |m: Message| async move {
            let long = if m.text() == "long" { "😀".repeat(5000) } else { "failed".to_owned() };
            Err::<(), _>(Error::other(long))
        });

        recorder.feed(TestMessage::private(42, "my secret")).await;
        recorder.feed(TestMessage::private(42, "long")).await;
        let reports = reports(&recorder, 2).await;
        assert_eq!(reports.len(), 2, "{reports:?}");
        assert_eq!(reports.iter().any(|report| report.contains("my secret")), include);
        assert!(reports.iter().all(|report| report.encode_utf16().count() <= 4096));
    }
}
