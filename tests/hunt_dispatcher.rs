//! How the dispatcher treats handlers: per-chat order, the concurrency cap, panics, errors, and `stop`.
//!
//! Each test feeds a test client and reads what the handlers did, so every check is offline.

use std::future::{Future, Ready};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use vaegram::enums::ClientEvent;
use vaegram::filters;
use vaegram::handlers::{HandlerError, UpdateKind};
use vaegram::test::{
    CallKind, CallRecorder, TestBuilder, TestCallbackQuery, TestChat, TestMessage, TestUpdate, TestUser,
};
use vaegram::types::Message;
use vaegram::utils::get_channel_id;
use vaegram::{Client, Error};

const SECOND: Duration = Duration::from_secs(1);

/// Runs `f` and fails if it takes 5 seconds: a test client answers at once.
async fn soon<T>(f: impl Future<Output = T>) -> T {
    tokio::time::timeout(5 * SECOND, f).await.expect("it hung")
}

type Log = Arc<Mutex<Vec<String>>>;

fn log() -> Log {
    Arc::new(Mutex::new(Vec::new()))
}

fn taken(log: &Log) -> Vec<String> {
    log.lock().unwrap().clone()
}

/// Waits for the next `messages.sendMessage` the client sends.
async fn next_send(recorder: &CallRecorder) -> CallKind {
    loop {
        let call = soon(recorder.recv()).await.expect("the client is gone");
        if call.method == "messages.sendMessage" {
            return call.kind;
        }
    }
}

fn sent_text(kind: &CallKind) -> (i64, &str) {
    let CallKind::SendMessage { chat_id, text, .. } = kind else { panic!("not a send: {kind:?}") };
    (*chat_id, text.as_str())
}

/// A panic the client reported: the route, chat and message it carried.
type Panic = (UpdateKind, Option<i64>, Option<String>);

/// The panics the client reported.
fn panics(client: &Client) -> Arc<Mutex<Vec<Panic>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    client.on_event(move |event| {
        if let ClientEvent::HandlerPanicked { kind, chat_id, message, .. } = event {
            log.lock().unwrap().push((kind, chat_id, message));
        }
    });
    seen
}

/// A handler that records each message's text, for one of the later groups.
fn recording(log: &Log) -> impl Fn(Message) -> Ready<vaegram::Result<()>> + Send + Sync + 'static {
    let log = log.clone();
    move |msg: Message| {
        log.lock().unwrap().push(msg.text().to_owned());
        std::future::ready(Ok(()))
    }
}

/// A handler body that always panics, on the first poll of the future it is given.
fn boom() -> vaegram::Result<()> {
    panic!("handler boom")
}

#[tokio::test]
async fn a_slow_handler_in_one_chat_does_not_delay_another() {
    let (client, recorder) = TestBuilder::new().ordered(true).recording();
    let log = log();
    client.on_message(filters::all(), {
        let log = log.clone();
        move |msg| {
            let log = log.clone();
            async move {
                if msg.chat.id == 1 {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
                log.lock().unwrap().push(msg.text().to_owned());
                Ok(())
            }
        }
    });

    // One chat each, so `ordered` has no reason to hold the second back.
    soon(recorder.dispatch(TestMessage::private(1, "slow"))).await;
    soon(recorder.dispatch(TestMessage::private(2, "fast"))).await;
    soon(recorder.settle()).await;
    assert_eq!(taken(&log), ["fast", "slow"], "chat 2 waited for chat 1's slow handler");
}

#[tokio::test]
async fn without_ordered_one_chat_runs_its_updates_at_once() {
    let (client, recorder) = Client::recording();
    let log = log();
    client.on_message(filters::all(), {
        let log = log.clone();
        move |msg| {
            let log = log.clone();
            async move {
                if msg.text() == "slow" {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
                log.lock().unwrap().push(msg.text().to_owned());
                Ok(())
            }
        }
    });

    soon(recorder.dispatch(TestMessage::private(42, "slow"))).await;
    soon(recorder.dispatch(TestMessage::private(42, "fast"))).await;
    soon(recorder.settle()).await;
    // Without `ordered` the chat's second update isn't held behind its first.
    assert_eq!(taken(&log), ["fast", "slow"]);
}

#[tokio::test]
async fn ordered_holds_a_press_behind_the_message_before_it() {
    let (client, recorder) = TestBuilder::new().ordered(true).recording();
    let log = log();
    client.on_message(filters::all(), {
        let log = log.clone();
        move |_| {
            let log = log.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                log.lock().unwrap().push("message".to_owned());
                Ok(())
            }
        }
    });
    client.on_callback_query(filters::all(), {
        let log = log.clone();
        move |query| {
            let log = log.clone();
            async move {
                log.lock().unwrap().push("press".to_owned());
                query.answer().await
            }
        }
    });

    // Both are updates of the private chat 42, so the press waits for the message before it.
    soon(recorder.dispatch(TestMessage::private(42, "hi"))).await;
    soon(recorder.dispatch(TestCallbackQuery::new(42, 42, 1, "x"))).await;
    soon(recorder.settle()).await;
    assert_eq!(taken(&log), ["message", "press"], "the press overtook the message of its chat");
}

#[tokio::test]
async fn a_chat_waiting_behind_its_own_handler_does_not_hold_the_only_slot() {
    let (client, recorder) = TestBuilder::new().ordered(true).max_concurrent_handlers(1).recording();
    let log = log();
    let (now, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (running, most) = (now.clone(), peak.clone());
    let (log_in, running_in, most_in) = (log.clone(), running.clone(), most.clone());
    client.on_message(filters::all(), move |msg| {
        let (log, running, most) = (log_in.clone(), running_in.clone(), most_in.clone());
        async move {
            most.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            if msg.text() == "a1" {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            log.lock().unwrap().push(msg.text().to_owned());
            running.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        }
    });

    for text in ["a1", "a2"] {
        soon(recorder.dispatch(TestMessage::private(7, text))).await;
    }
    soon(recorder.dispatch(TestMessage::private(8, "b"))).await;
    soon(recorder.settle()).await;
    // Chat 7's second update waited behind its first without taking the only slot: chat 8 ran in between.
    assert_eq!(most.load(Ordering::SeqCst), 1, "the cap was not kept");
    assert_eq!(taken(&log), ["a1", "b", "a2"]);
}

#[tokio::test]
async fn an_error_stops_later_groups_and_the_update_is_named_to_on_error() {
    let (client, recorder) = Client::recording();
    let log = log();
    let errors: Arc<Mutex<Vec<HandlerError>>> = Arc::default();
    let seen = errors.clone();
    client.on_error(move |error| {
        seen.lock().unwrap().push(error);
        async {}
    });
    client.on_message(filters::command("fail"), |_| async { Err::<(), Error>(Error::Unexpected("handler failed")) });
    client.on_message(filters::command("fail"), recording(&log)).group(1);

    soon(recorder.feed(TestMessage::private(42, "/fail").id(7))).await;
    assert!(taken(&log).is_empty(), "a handler in a later group ran after an error");

    let got = errors.lock().unwrap();
    assert_eq!(got.len(), 1, "{got:?}");
    let error = &got[0];
    let named = (error.kind, error.chat_id, error.message_id, error.user_id, error.query_id);
    assert_eq!(named, (UpdateKind::Message, Some(42), Some(7), Some(42), None), "{error:?}");
    assert!(matches!(error.error, Error::Unexpected("handler failed")), "{error:?}");
}

#[tokio::test]
async fn a_panicking_handler_is_reported_and_stops_only_its_own_update() {
    let (client, recorder) = Client::recording();
    let log = log();
    let panics = panics(&client);
    let errors = Arc::new(Mutex::new(Vec::new()));
    let seen = errors.clone();
    client.on_error(move |_| {
        seen.lock().unwrap().push(());
        async {}
    });
    client.on_message(filters::command("boom"), |_| async { boom() });
    client.on_message(filters::command("boom"), recording(&log)).group(1);
    client.on_message(filters::all(), recording(&log)).group(2);

    soon(recorder.feed(TestMessage::private(42, "/boom"))).await;
    let got = panics.lock().unwrap().clone();
    assert_eq!(got, [(UpdateKind::Message, Some(42), Some("handler boom".to_owned()))]);
    assert!(errors.lock().unwrap().is_empty(), "a panic reached on_error");
    assert!(taken(&log).is_empty(), "a later group ran after the panic");
    // The panic stops that update's later groups only: the next update goes through.
    soon(recorder.feed(TestMessage::private(42, "ok"))).await;
    assert_eq!(taken(&log), ["ok"], "delivery stopped after a panic");
}

#[tokio::test]
async fn a_panicking_filter_counts_as_not_matching() {
    let (client, recorder) = Client::recording();
    let log = log();
    let panics = panics(&client);
    client.on_message(
        filters::create(|msg: &Message| {
            assert!(msg.text() != "bad", "filter boom");
            true
        }),
        recording(&log),
    );

    soon(recorder.feed(TestMessage::private(42, "bad"))).await;
    assert!(taken(&log).is_empty(), "the handler ran for a panicking filter");
    let got = panics.lock().unwrap().clone();
    assert_eq!(got, [(UpdateKind::Message, Some(42), Some("filter boom".to_owned()))]);
    soon(recorder.feed(TestMessage::private(42, "ok"))).await;
    assert_eq!(taken(&log), ["ok"]);
}

#[tokio::test]
async fn stop_waits_for_the_handler_already_running() {
    let (client, recorder) = Client::recording();
    let (started, mut began) = tokio::sync::mpsc::unbounded_channel::<()>();
    let finished = Arc::new(AtomicBool::new(false));
    client.on_message(filters::command("slow"), {
        let finished = finished.clone();
        move |_| {
            let (started, finished) = (started.clone(), finished.clone());
            async move {
                let _ = started.send(());
                tokio::time::sleep(Duration::from_millis(120)).await;
                finished.store(true, Ordering::SeqCst);
                Ok(())
            }
        }
    });
    let running = client.clone();
    let run = tokio::spawn(async move { running.run().await });

    soon(recorder.push_stream(TestMessage::private(42, "/slow"))).await.unwrap();
    soon(began.recv()).await.expect("the handler never started");
    client.stop();
    let result = soon(run).await.unwrap();
    assert!(result.is_ok(), "{result:?}");
    assert!(finished.load(Ordering::SeqCst), "stop returned before the running handler finished");
}

#[tokio::test]
async fn stop_with_timeout_cancels_the_handler_and_reports_it_as_timed_out() {
    let (client, recorder) = Client::recording();
    let (started, mut began) = tokio::sync::mpsc::unbounded_channel::<()>();
    let finished = Arc::new(AtomicBool::new(false));
    let errors: Arc<Mutex<Vec<HandlerError>>> = Arc::default();
    let seen = errors.clone();
    client.on_error(move |error| {
        seen.lock().unwrap().push(error);
        async {}
    });
    client.on_message(filters::command("stuck"), {
        let finished = finished.clone();
        move |_| {
            let (started, finished) = (started.clone(), finished.clone());
            async move {
                let _ = started.send(());
                tokio::time::sleep(Duration::from_secs(30)).await;
                finished.store(true, Ordering::SeqCst);
                Ok(())
            }
        }
    });
    let running = client.clone();
    let run = tokio::spawn(async move { running.run().await });

    soon(recorder.push_stream(TestMessage::private(42, "/stuck").id(9))).await.unwrap();
    soon(began.recv()).await.expect("the handler never started");
    client.stop_with_timeout(Duration::from_millis(30));
    let result = soon(run).await.unwrap();
    assert!(result.is_ok(), "{result:?}");
    assert!(!finished.load(Ordering::SeqCst), "the cancelled handler ran to the end");

    let got = errors.lock().unwrap();
    assert_eq!(got.len(), 1, "{got:?}");
    let error = &got[0];
    assert_eq!((error.kind, error.chat_id, error.message_id), (UpdateKind::Message, Some(42), Some(9)));
    assert!(matches!(error.error, Error::Timeout), "{error:?}");
}

#[tokio::test]
async fn a_panicking_on_error_does_not_take_run_down_with_it() {
    let (client, recorder) = Client::recording();
    let (started, mut began) = tokio::sync::mpsc::unbounded_channel::<()>();
    // An `on_error` that panics, as one reporting a cancelled handler is awaited.
    client.on_error(|_| async { panic!("on_error boom") });
    client.on_message(filters::command("stuck"), move |_| {
        let started = started.clone();
        async move {
            let _ = started.send(());
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(())
        }
    });
    let running = client.clone();
    let run = tokio::spawn(async move { running.run().await });

    soon(recorder.push_stream(TestMessage::private(42, "/stuck"))).await.unwrap();
    soon(began.recv()).await.expect("the handler never started");
    client.stop_with_timeout(Duration::from_millis(30));
    // A panic in `on_error` is caught while a handler's own error is reported: it must not end `run` here either.
    let result = soon(run).await.expect("run panicked instead of returning");
    assert!(result.is_ok(), "{result:?}");
}

#[tokio::test]
async fn a_handler_can_register_a_handler_for_the_next_updates() {
    let (client, recorder) = Client::recording();
    let log = log();
    client.on_message(filters::command("add"), {
        let log = log.clone();
        move |msg| {
            let later = log.clone();
            let log = log.clone();
            async move {
                log.lock().unwrap().push("add".to_owned());
                msg.client().on_message(filters::text(), move |next| {
                    let later = later.clone();
                    async move {
                        later.lock().unwrap().push(next.text().to_owned());
                        Ok(())
                    }
                });
                Ok(())
            }
        }
    });

    soon(recorder.feed(TestMessage::private(42, "/add"))).await;
    assert_eq!(taken(&log), ["add"], "the handler just registered ran for the update being handled");
    soon(recorder.feed(TestMessage::private(42, "hi"))).await;
    assert_eq!(taken(&log), ["add", "hi"], "the handler registered mid-run never saw a later update");
}

#[cfg(feature = "unstable-raw")]
#[tokio::test]
async fn duplicate_updates_with_the_same_pts_reach_the_handler_once() {
    use vaegram::raw::{base, types};

    let (client, recorder) = Client::recording();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (ran, mut runs) = tokio::sync::mpsc::unbounded_channel::<()>();
    let log = seen.clone();
    client.on_deleted_messages(filters::all(), move |deleted| {
        let (log, ran) = (log.clone(), ran.clone());
        async move {
            log.lock().unwrap().push(deleted.message_ids.clone());
            let _ = ran.send(());
            Ok(())
        }
    });
    // Runs on the dispatcher for every update it hands to the handlers, so its count is the delivery count.
    let released = Arc::new(AtomicUsize::new(0));
    let counted = released.clone();
    client.on_raw_update(move |_, _| {
        counted.fetch_add(1, Ordering::SeqCst);
        async { Ok::<(), Error>(()) }
    });
    let running = client.clone();
    let run = tokio::spawn(async move { running.run().await });

    // The same batch twice, as a pushed update Telegram sends again after a lost connection.
    let batch = || {
        let update = types::UpdateDeleteMessages { messages: vec![7], pts: 1, pts_count: 1 };
        base::Updates::Updates(Box::new(types::Updates {
            updates: vec![base::Update::UpdateDeleteMessages(Box::new(update))],
            users: Vec::new(),
            chats: Vec::new(),
            date: 0,
            seq: 0,
        }))
    };
    for _ in 0..2 {
        soon(recorder.push_stream(TestUpdate::Raw(batch()))).await.unwrap();
    }
    // Closing the stream lets `run` read what was pushed, then return; its handlers outlive it.
    recorder.close_stream();
    let result = soon(run).await.unwrap();
    assert!(matches!(result, Err(Error::Disconnected)), "{result:?}");
    assert_eq!(released.load(Ordering::SeqCst), 1, "the duplicate reached the handlers");
    soon(runs.recv()).await.expect("the handler never ran");
    assert_eq!(*seen.lock().unwrap(), [vec![7]], "the duplicate reached the handler");
    assert!(
        recorder.calls().iter().all(|call| call.method != "updates.getDifference"),
        "the duplicate asked for a difference: {:?}",
        recorder.calls()
    );
}

#[tokio::test]
async fn an_edited_channel_post_reaches_on_edited_message() {
    let (client, recorder) = Client::recording();
    let log = log();
    client.on_message(filters::all(), recording(&log));
    client.on_edited_message(filters::all(), {
        let log = log.clone();
        move |msg| {
            let log = log.clone();
            async move {
                log.lock().unwrap().push(format!("{} {} {}", msg.chat.id, msg.text(), msg.edit_date.is_some()));
                Ok(())
            }
        }
    });

    let channel = TestChat::channel(5);
    let post = TestMessage::in_chat(channel, TestUser::new(1), "fixed").id(3);
    soon(recorder.feed(TestUpdate::EditedMessage(post))).await;
    assert_eq!(
        taken(&log),
        [format!("{} fixed true", get_channel_id(5))],
        "the edit of a channel post went to on_message"
    );
}

#[tokio::test]
async fn a_second_run_is_refused_while_one_is_going() {
    let (client, recorder) = Client::recording();
    let running = client.clone();
    let run = tokio::spawn(async move { running.run().await });

    soon(recorder.push_stream(TestMessage::private(1, "x"))).await.unwrap();
    let error = client.run().await.unwrap_err();
    assert!(matches!(&error, Error::InvalidArgument(m) if m.contains("already running")), "{error:?}");
    client.stop();
    assert!(soon(run).await.unwrap().is_ok());
}

#[tokio::test]
async fn a_client_runs_again_after_a_stop() {
    let (client, recorder) = Client::recording();
    client.on_message(filters::command("ping"), |msg| async move { msg.reply("pong").await });

    for round in 0..2 {
        let running = client.clone();
        let run = tokio::spawn(async move { running.run().await });
        soon(recorder.push_stream(TestMessage::private(42, "/ping"))).await.unwrap();
        assert_eq!(sent_text(&next_send(&recorder).await), (42, "pong"), "round {round}");
        client.stop();
        assert!(soon(run).await.unwrap().is_ok(), "round {round}");
    }
}

#[tokio::test]
async fn raw_handlers_see_pushed_updates_in_arrival_order() {
    let (client, recorder) = Client::recording();
    let (seen, mut arrivals) = tokio::sync::mpsc::unbounded_channel::<Option<i64>>();
    client.on_raw_update(move |_, update| {
        // Runs on the dispatcher, before the future is spawned: this order is the arrival order.
        let _ = seen.send(update.user_ids().next());
        async { Ok::<(), Error>(()) }
    });
    let running = client.clone();
    let run = tokio::spawn(async move { running.run().await });

    for chat in [1, 2, 3] {
        soon(recorder.push_stream(TestMessage::private(chat, "hi"))).await.unwrap();
    }
    let mut got = Vec::new();
    for _ in 0..3 {
        got.push(soon(arrivals.recv()).await.expect("the raw handler stopped"));
    }
    assert_eq!(got, [Some(1), Some(2), Some(3)]);
    client.stop();
    assert!(soon(run).await.unwrap().is_ok());
}
