//! The `Albums` plugin: which messages it puts together, when it hands them over, and what the bot's own handlers
//! still get.
//!
//! A `TestMessage` can't be part of an album, so the messages are fed as raw updates (`unstable-raw`).
#![cfg(all(feature = "plugins", feature = "unstable-raw"))]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use vaegram::enums::ClientEvent;
use vaegram::handlers::{Next, UpdateContext};
use vaegram::plugins::{Album, Albums, Plugin, Setup};
use vaegram::prelude::*;
use vaegram::raw::{base, types};
use vaegram::test::{CallKind, TestUpdate, TestUser};
use vaegram::utils::get_peer;

const DATE: i32 = 1_700_000_000;

type Log = Arc<Mutex<Vec<String>>>;

fn note(log: &Log, line: impl Into<String>) {
    log.lock().unwrap().push(line.into());
}

fn lines(log: &Log) -> Vec<String> {
    std::mem::take(&mut *log.lock().unwrap())
}

async fn pass(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

/// A photo from the user `user_id` in the private chat with them, part of the album `group`.
fn photo(user_id: i64, id: i32, group: Option<i64>, caption: &str) -> base::Message {
    let media =
        types::MessageMediaPhoto { spoiler: false, live_photo: false, photo: None, ttl_seconds: None, video: None };
    let mut message = types::Message::new(id, get_peer(user_id), DATE, caption.to_owned());
    message.media = Some(base::MessageMedia::MessageMediaPhoto(Box::new(media)));
    message.grouped_id = group;
    base::Message::Message(Box::new(message))
}

fn carrier(update: base::Update) -> TestUpdate {
    let updates = types::Updates { updates: vec![update], users: Vec::new(), chats: Vec::new(), date: DATE, seq: 0 };
    TestUpdate::Raw(base::Updates::Updates(Box::new(updates)))
}

fn new(message: base::Message) -> TestUpdate {
    let update = types::UpdateNewMessage { message, pts: 1, pts_count: 1 };
    carrier(base::Update::UpdateNewMessage(Box::new(update)))
}

fn part(user_id: i64, id: i32, group: i64) -> TestUpdate {
    new(photo(user_id, id, Some(group), ""))
}

fn describe(album: &Album) -> String {
    let ids: Vec<i32> = album.messages().iter().map(|m| m.id).collect();
    format!("{} {ids:?}", album.chat().id)
}

/// The plugin with a handler that writes each album to `log`.
fn logging(log: &Log) -> Albums {
    let log = log.clone();
    Albums::new(move |album: Album| {
        note(&log, describe(&album));
        async { Ok(()) }
    })
}

/// A handler of the bot's own that writes each message it gets to `log`.
fn log_messages(client: &Client, log: &Log) {
    let log = log.clone();
    client.on_message(filters::all(), move |msg| {
        note(&log, format!("message {}", msg.id));
        async { Ok(()) }
    });
}

#[tokio::test(start_paused = true)]
async fn parts_out_of_order_arrive_as_one_album_in_order() {
    let (client, recorder) = Client::recording();
    recorder.know_user(TestUser::new(7));
    let log = Log::default();
    let seen = log.clone();
    let albums = Albums::new(move |album: Album| {
        let from = album.sender().map(|user| user.id);
        note(&seen, format!("{} {:?} from {from:?}", describe(&album), album.caption()));
        async move { album.reply("got it").await }
    });
    client.plugin(albums).unwrap();

    // The parts take longer than the wait in all, but no gap between two does.
    recorder.feed(part(7, 3, 50)).await;
    pass(400).await;
    recorder.feed(part(7, 1, 50)).await;
    pass(400).await;
    recorder.feed(new(photo(7, 2, Some(50), "the trip"))).await;
    pass(400).await;
    assert!(lines(&log).is_empty(), "handed over while parts were still coming");
    pass(200).await;
    assert_eq!(lines(&log), ["7 [1, 2, 3] Some(\"the trip\") from Some(7)"]);
    assert_eq!(recorder.sent_texts(7), ["got it"]);
    assert!(
        recorder
            .calls()
            .iter()
            .any(|call| matches!(&call.kind, CallKind::SendMessage { reply_to_message_id: Some(1), .. }))
    );
}

#[tokio::test(start_paused = true)]
async fn albums_of_two_chats_do_not_mix() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    client.plugin(logging(&log)).unwrap();
    // The same album id in both, so only the chat tells them apart.
    for (user_id, id) in [(7, 1), (8, 2), (7, 3), (8, 4)] {
        recorder.feed(part(user_id, id, 50)).await;
    }
    pass(600).await;
    let mut albums = lines(&log);
    albums.sort();
    assert_eq!(albums, ["7 [1, 3]", "8 [2, 4]"]);
}

#[tokio::test(start_paused = true)]
async fn the_bots_handlers_get_single_photos_and_no_parts() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    log_messages(&client, &log);
    client.plugin(logging(&log)).unwrap();
    recorder.feed(new(photo(7, 1, None, "alone"))).await;
    recorder.feed(part(7, 2, 50)).await;
    assert_eq!(lines(&log), ["message 1"]);
    pass(600).await;
    assert_eq!(lines(&log), ["7 [2]"]);
}

#[tokio::test(start_paused = true)]
async fn also_pass_gives_the_parts_to_the_bots_handlers_too() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    log_messages(&client, &log);
    client.plugin(logging(&log).also_pass()).unwrap();
    recorder.feed(part(7, 1, 50)).await;
    recorder.feed(part(7, 2, 50)).await;
    pass(600).await;
    assert_eq!(lines(&log), ["message 1", "message 2", "7 [1, 2]"]);
}

/// Keeps every update of one user from the bot's handlers.
struct Gate(i64);

impl Plugin for Gate {
    fn name(&self) -> &str {
        "gate"
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        let refused = self.0;
        setup.outer_middleware(move |ctx: UpdateContext, next: Next| async move {
            if ctx.user_id() == Some(refused) { Ok(()) } else { next.run(ctx).await }
        });
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn a_gate_installed_later_keeps_a_refused_users_album_out() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    client.plugin(logging(&log)).unwrap();
    client.plugin(Gate(13)).unwrap();
    for (user_id, id) in [(13, 1), (7, 2), (13, 3), (7, 4)] {
        recorder.feed(part(user_id, id, 50)).await;
    }
    pass(600).await;
    assert_eq!(lines(&log), ["7 [2, 4]"]);
}

#[tokio::test(start_paused = true)]
async fn ten_parts_go_out_at_once_and_a_late_one_starts_a_new_album() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    client.plugin(logging(&log)).unwrap();
    for id in 1..=10 {
        recorder.feed(part(7, id, 50)).await;
    }
    pass(1).await;
    assert_eq!(lines(&log), ["7 [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]"]);
    // The timer of the album that went out comes first, and must leave this one alone.
    pass(300).await;
    recorder.feed(part(7, 11, 50)).await;
    pass(300).await;
    assert!(lines(&log).is_empty(), "the first album's timer took the second");
    pass(300).await;
    assert_eq!(lines(&log), ["7 [11]"]);
}

#[tokio::test(start_paused = true)]
async fn a_business_chats_album_is_collected() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    client.plugin(logging(&log)).unwrap();
    for id in [2, 1] {
        let update = types::UpdateBotNewBusinessMessage {
            connection_id: "shop".into(),
            message: photo(7, id, Some(50), ""),
            reply_to_message: None,
            qts: 1,
        };
        recorder.feed(carrier(base::Update::UpdateBotNewBusinessMessage(Box::new(update)))).await;
    }
    pass(600).await;
    assert_eq!(lines(&log), ["7 [1, 2]"]);
}

#[tokio::test(start_paused = true)]
async fn past_a_thousand_waiting_albums_the_oldest_goes_out_early() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    client.plugin(logging(&log)).unwrap();
    for id in 1..=1001 {
        recorder.feed(part(7, id, i64::from(id))).await;
    }
    pass(1).await;
    assert_eq!(lines(&log), ["7 [1]"]);
    pass(600).await;
    assert_eq!(lines(&log).len(), 1000);
}

/// Starts `run` on a task of its own and returns once it takes updates. Only for tests in real time: `run` waits for
/// the storage's own thread, and a paused clock jumps to the next timer meanwhile.
async fn start(client: &Client) -> tokio::task::JoinHandle<Result<()>> {
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    client.on_start(move |_| {
        let _ = started.send(());
        async { Ok(()) }
    });
    let running = client.clone();
    let run = tokio::spawn(async move { running.run().await });
    starts.recv().await.unwrap();
    run
}

#[tokio::test]
async fn stop_hands_over_what_waits_and_waits_for_the_handler() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    let seen = log.clone();
    let albums = Albums::new(move |album: Album| {
        let seen = seen.clone();
        async move {
            pass(100).await;
            note(&seen, describe(&album));
            Ok(())
        }
    });
    client.plugin(albums.wait(Duration::from_secs(30))).unwrap();
    let run = start(&client).await;
    recorder.feed(part(7, 2, 50)).await;
    recorder.feed(part(7, 1, 50)).await;
    client.stop();
    // Well before the 30 seconds the album would wait on its own.
    tokio::time::timeout(Duration::from_secs(20), run).await.expect("run hangs").unwrap().unwrap();
    assert_eq!(lines(&log), ["7 [1, 2]"]);
}

#[tokio::test]
async fn stop_with_timeout_ends_an_album_handler_that_hangs() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    let errors = log.clone();
    client.on_error(move |failed| {
        note(&errors, format!("timeout {}", matches!(failed.error, Error::Timeout)));
        async {}
    });
    client.plugin(Albums::new(|_: Album| std::future::pending::<Result<()>>())).unwrap();
    let run = start(&client).await;
    recorder.feed(part(7, 1, 50)).await;
    client.stop_with_timeout(Duration::from_millis(100));
    tokio::time::timeout(Duration::from_secs(20), run).await.expect("run hangs").unwrap().unwrap();
    assert_eq!(lines(&log), ["timeout true"]);
}

#[tokio::test(start_paused = true)]
async fn an_error_and_a_panic_go_where_a_message_handlers_go() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    let (errors, events) = (log.clone(), log.clone());
    client.on_error(move |failed| {
        note(&errors, format!("error {:?} {}", failed.kind, failed.error));
        async {}
    });
    client.on_event(move |event| {
        if let ClientEvent::HandlerPanicked { kind, message, .. } = event {
            note(&events, format!("panic {kind:?} {message:?}"));
        }
    });
    let albums = Albums::new(|album: Album| {
        // Before the handler's future, where a panic is easy to miss.
        assert!(album.caption() != Some("panic"), "bad album");
        async { Err::<(), _>(Error::InvalidArgument("no")) }
    });
    client.plugin(albums).unwrap();
    recorder.feed(new(photo(7, 1, Some(50), "error"))).await;
    pass(600).await;
    recorder.feed(new(photo(7, 2, Some(51), "panic"))).await;
    pass(600).await;
    assert_eq!(lines(&log), ["error Message invalid argument: no", "panic Message Some(\"bad album\")"]);
}

#[tokio::test]
async fn a_wait_that_cannot_work_is_refused() {
    for wait in [Duration::ZERO, Duration::MAX] {
        let (client, _recorder) = Client::recording();
        let refused = client.plugin(logging(&Log::default()).wait(wait));
        assert!(matches!(refused, Err(Error::InvalidArgument(_))), "{wait:?}: {refused:?}");
    }
}
