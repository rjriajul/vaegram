//! The broadcast plugin: how fast it sends, how it sorts the chats, and what a job that ends early leaves behind.
#![cfg(feature = "plugins")]

use std::ops::RangeInclusive;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::{Instant, sleep};
use vaegram::RpcError;
use vaegram::plugins::{Broadcast, BroadcastHandle, Plugin, Setup};
use vaegram::prelude::*;
use vaegram::session::AutoSleep;
use vaegram::test::{CallKind, Reply, Script, TestBuilder, TestChat, TestMessage, TestUser};

#[cfg(feature = "bot-api")]
use crate::bot_api_stub;

const CHANNEL: i64 = -1_001_234_567_890;
const SECOND: Duration = Duration::from_secs(1);

/// The chat and time of each text Telegram was asked to send.
type Sends = Arc<Mutex<Vec<(i64, Instant)>>>;

/// A bot with the plugin, which knows `users`, so a send to one is a single request.
fn bot((client, script): (Client, Script), users: RangeInclusive<i64>) -> (Client, Script, BroadcastHandle) {
    script.auto_reply(true);
    for user in users {
        script.know_user(TestUser::new(user));
    }
    let plugin = Broadcast::new();
    let broadcast = plugin.handle();
    client.plugin(plugin).unwrap();
    (client, script, broadcast)
}

/// Fails each text to a chat `error` has an error for, and logs them all.
fn on_send(script: &Script, error: impl Fn(i64) -> Option<RpcError> + Send + Sync + 'static) -> Sends {
    let sends = Sends::default();
    let log = sends.clone();
    script.on_call("messages.sendMessage", move |call| {
        let CallKind::SendMessage { chat_id, .. } = call.kind else { return Reply::OkDefault };
        log.lock().unwrap().push((chat_id, Instant::now()));
        error(chat_id).map_or(Reply::OkDefault, Reply::from)
    });
    sends
}

fn chats(sends: &Sends) -> Vec<i64> {
    sends.lock().unwrap().iter().map(|(chat, _)| *chat).collect()
}

fn refused(name: &str) -> Option<RpcError> {
    Some(RpcError::new(400, name, None))
}

fn range(ids: RangeInclusive<i64>) -> Vec<i64> {
    ids.collect()
}

#[tokio::test(start_paused = true)]
async fn each_chat_gets_it_once_and_never_faster_than_the_rate() {
    let (_client, script, broadcast) = bot(Client::scripted(), 1..=60);
    let sends = on_send(&script, |_| None);
    let job = broadcast.text("news").to(1..=60).to([1, 30, 60]).start().unwrap();
    let report = job.wait().await;

    assert_eq!(chats(&sends), range(1..=60));
    assert_eq!(report.sent, range(1..=60));
    assert!(report.gone.is_empty() && report.failed.is_empty() && report.left.is_empty(), "{report:?}");
    let progress = job.progress();
    assert_eq!((progress.total, progress.sent, progress.left()), (60, 60, 0));

    let sends = sends.lock().unwrap();
    assert!(sends.windows(2).all(|pair| pair[1].1 - pair[0].1 >= SECOND / 25), "faster than 25 a second");
    assert!(sends[59].1 - sends[0].1 < 3 * SECOND, "far slower than 25 a second");
}

#[tokio::test(start_paused = true)]
async fn chats_that_are_gone_are_told_from_those_that_failed() {
    let (_client, script, broadcast) = bot(Client::scripted(), 1..=5);
    script.know_chat(TestChat::supergroup(CHANNEL));
    on_send(&script, |chat| match chat {
        2 => refused("USER_IS_BLOCKED"),
        3 => refused("INPUT_USER_DEACTIVATED"),
        4 => refused("PEER_ID_INVALID"),
        CHANNEL => refused("CHANNEL_PRIVATE"),
        // Not something a user's own chat can answer, so it says nothing about the user.
        5 => refused("CHANNEL_PRIVATE"),
        // The bot is muted, not removed.
        -10 => refused("CHAT_WRITE_FORBIDDEN"),
        _ => None,
    });
    let report = broadcast.text("news").to([1, 2, 3, 4, 5, CHANNEL, -10]).start().unwrap().wait().await;

    assert_eq!(report.sent, [1]);
    assert_eq!(report.gone, [2, 3, 4, CHANNEL]);
    let failed: Vec<i64> = report.failed.iter().map(|(chat, _)| *chat).collect();
    assert_eq!(failed, [5, -10]);
    assert!(report.failed[1].1.is_chat_write_forbidden(), "{report:?}");
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_job_lists_the_rest_and_a_new_one_finishes_it() {
    let (_client, script, broadcast) = bot(Client::scripted(), 1..=100);
    let sends = on_send(&script, |_| None);
    let job = broadcast.text("news").to(1..=100).start().unwrap();
    while job.progress().sent < 50 {
        sleep(Duration::from_millis(10)).await;
    }
    job.cancel();
    let report = job.wait().await;

    let done = report.sent.len() as i64;
    assert!((50..100).contains(&done), "{done} sent");
    assert_eq!((&report.sent, &report.left), (&range(1..=done), &range(done + 1..=100)));
    sleep(10 * SECOND).await;
    assert_eq!(chats(&sends), report.sent, "it went on after the cancel");

    let rest = broadcast.text("news").to(report.left.iter().copied()).start().unwrap().wait().await;
    assert!(rest.left.is_empty());
    assert_eq!(chats(&sends), range(1..=100));
}

// In real time: `run` waits on its storage thread, and a paused clock would leap ahead meanwhile.
#[tokio::test]
async fn stopping_the_client_ends_the_jobs_and_frees_the_handler_waiting_for_one() {
    let (client, script, broadcast) = bot(Client::scripted(), 1..=1000);
    let sends = on_send(&script, |_| None);
    let (done, mut reports) = tokio::sync::mpsc::unbounded_channel();
    let mut router = Router::new();
    router.message().handle(filters::command("go"), move |_: Message, Dep(broadcast): Dep<BroadcastHandle>| {
        let done = done.clone();
        async move {
            let job = broadcast.text("news").to(1..=1000).start()?;
            let queued = broadcast.text("more").to([7]).start()?;
            let _ = done.send((job.wait().await, queued.wait().await));
            Ok::<_, Error>(())
        }
    });
    client.include_router(router);
    let running = client.clone();
    let run = tokio::spawn(async move { running.run().await });
    script.push_stream(TestMessage::private(1, "/go")).await.unwrap();
    while chats(&sends).len() < 3 {
        sleep(Duration::from_millis(5)).await;
    }
    client.stop();
    tokio::time::timeout(10 * SECOND, run).await.expect("run waits for the job").unwrap().unwrap();

    let (report, queued) = reports.recv().await.unwrap();
    let sent = report.sent.len() as i64;
    assert!((3..1000).contains(&sent), "{sent} sent");
    assert_eq!((&report.sent, &report.left), (&range(1..=sent), &range(sent + 1..=1000)));
    assert!(queued.sent.is_empty());
    assert_eq!(queued.left, [7]);
    sleep(SECOND / 5).await;
    assert_eq!(chats(&sends), report.sent, "it went on after the stop");

    // The plugin works again with the next run.
    let report = broadcast.text("news").to([1]).start().unwrap().wait().await;
    assert_eq!(report.sent, [1]);
}

// In real time, as the test above.
#[tokio::test]
async fn a_stop_with_a_short_timeout_still_hands_the_report_to_the_handler() {
    let (client, script, _) = bot(TestBuilder::new().auto_sleep(AutoSleep::new()).scripted(), 1..=50);
    // Every send sleeps past the deadline.
    let sends = on_send(&script, |_| Some(RpcError::new(420, "FLOOD_WAIT", Some(30))));
    let (done, mut reports) = tokio::sync::mpsc::unbounded_channel();
    let mut router = Router::new();
    router.message().handle(filters::command("go"), move |_: Message, Dep(broadcast): Dep<BroadcastHandle>| {
        let done = done.clone();
        async move {
            let job = broadcast.text("news").to(1..=50).start()?;
            let _ = done.send(job.wait().await);
            Ok::<_, Error>(())
        }
    });
    client.include_router(router);
    let running = client.clone();
    let run = tokio::spawn(async move { running.run().await });
    script.push_stream(TestMessage::private(1, "/go")).await.unwrap();
    while chats(&sends).len() < 3 {
        sleep(Duration::from_millis(5)).await;
    }
    client.stop_with_timeout(SECOND);
    tokio::time::timeout(4 * SECOND, run).await.expect("run went past the deadline").unwrap().unwrap();

    let report = reports.try_recv().expect("the handler was cancelled before it got the report");
    let unknown: Vec<i64> = report.unknown.iter().map(|(chat, _)| *chat).collect();
    assert!(unknown.len() >= 3, "{report:?}");
    assert_eq!([unknown, report.left.clone()].concat(), range(1..=50));
}

/// Panics once the message to chat 6 is out.
struct Panics;

impl Plugin for Panics {
    fn name(&self) -> &str {
        "panics"
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        setup.after_send(|message| assert_ne!(message.chat.id, 6, "on purpose"));
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn chats_that_may_have_the_message_are_not_among_the_refused() {
    let (client, script, broadcast) = bot(Client::scripted(), 1..=9);
    client.plugin(Panics).unwrap();
    script.on_call("messages.sendMessage", |call| {
        let CallKind::SendMessage { chat_id, .. } = call.kind else { return Reply::OkDefault };
        match chat_id {
            2 => RpcError::new(500, "INTERNAL", None).into(),
            3 => RpcError::new(400, "RANDOM_ID_DUPLICATE", None).into(),
            4 => Error::Timeout.into(),
            // Not an answer to this request, so it can't be read.
            5 => Reply::Bool(true),
            7 => RpcError::new(403, "CHAT_WRITE_FORBIDDEN", None).into(),
            8 => Error::Disconnected.into(),
            _ => Reply::OkDefault,
        }
    });
    let job = broadcast.text("news").to(1..=9).start().unwrap();
    let report = job.wait().await;

    let ids = |list: &[(i64, Error)]| list.iter().map(|(chat, _)| *chat).collect::<Vec<_>>();
    assert_eq!(report.sent, [1]);
    assert_eq!(ids(&report.unknown), [2, 3, 4, 5, 6, 8], "{report:?}");
    assert_eq!(ids(&report.failed), [7]);
    assert_eq!(report.left, [9], "a closed client can't send any more");
    assert_eq!((job.progress().unknown, job.progress().left()), (6, 1));
}

#[tokio::test(start_paused = true)]
async fn a_chat_not_found_is_gone_for_a_bot_but_not_for_a_user_account() {
    for (account, is_bot) in [(TestBuilder::new(), true), (TestBuilder::new().user(9, false), false)] {
        let (_client, script, broadcast) = bot(account.scripted(), 1..=1);
        script.fail_next("users.getUsers", Error::PeerNotFound(5));
        let report = broadcast.text("news").to([1, 5]).start().unwrap().wait().await;
        assert_eq!(report.sent, [1]);
        assert_eq!((report.gone.len(), report.failed.len()), if is_bot { (1, 0) } else { (0, 1) }, "{report:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_second_job_waits_for_the_first() {
    let (_client, script, broadcast) = bot(Client::scripted(), 1..=3);
    let first = broadcast.text("first").to(1..=3).start().unwrap();
    let second = broadcast.text("second").to(1..=3).start().unwrap();
    second.wait().await;
    assert_eq!(first.progress().sent, 3);
    let texts = |call: vaegram::test::RecordedCall| match call.kind {
        CallKind::SendMessage { text, .. } => Some(text),
        _ => None,
    };
    let texts: Vec<String> = script.calls().into_iter().filter_map(texts).collect();
    assert_eq!(texts, ["first", "first", "first", "second", "second", "second"]);
}

#[tokio::test(start_paused = true)]
async fn a_flood_wait_the_client_sleeps_off_pauses_the_whole_job() {
    let (_client, script, broadcast) = bot(TestBuilder::new().auto_sleep(AutoSleep::new()).scripted(), 1..=100);
    let sends = on_send(&script, |_| None);
    script.fail_next("messages.sendMessage", RpcError::new(420, "FLOOD_WAIT", Some(30)));
    let start = Instant::now();
    let report = broadcast.text("news").to(1..=100).start().unwrap().wait().await;

    assert_eq!((report.sent.len(), report.failed.len()), (100, 0));
    let mut reached = chats(&sends);
    reached.sort_unstable();
    assert_eq!(reached, range(1..=100));
    let during = |at: Instant| (2 * SECOND..30 * SECOND).contains(&(at - start));
    assert!(!sends.lock().unwrap().iter().any(|(_, at)| during(*at)), "it sent during the flood wait");
}

#[tokio::test(start_paused = true)]
async fn a_flood_wait_handed_over_fails_one_chat_and_holds_the_next_back() {
    let (_client, script, broadcast) = bot(Client::scripted(), 1..=3);
    let sends = on_send(&script, |_| None);
    script.fail_next("messages.sendMessage", RpcError::new(420, "FLOOD_WAIT", Some(300)));
    let start = Instant::now();
    let report = broadcast.text("news").to(1..=3).start().unwrap().wait().await;

    assert_eq!(report.sent, [2, 3]);
    let [(1, error)] = &report.failed[..] else { panic!("{report:?}") };
    assert_eq!(error.flood_wait(), Some(300 * SECOND));
    assert!(sends.lock().unwrap().iter().all(|(_, at)| *at - start >= 300 * SECOND));
}

/// Keeps every message the client sent.
struct Outbox(Arc<Mutex<Vec<Message>>>);

impl Plugin for Outbox {
    fn name(&self) -> &str {
        "outbox"
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        setup.after_send(move |message| self.0.lock().unwrap().push(message.clone()));
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn a_copy_has_the_keyboard_and_takes_one_request() {
    let (client, script, broadcast) = bot(Client::scripted(), 1..=7);
    let keyboard = InlineKeyboardMarkup::new([vec![InlineKeyboardButton::callback("Open", "open")]]);
    let source = client.send_message(7, "<b>news</b>").html().reply_markup(keyboard).await.unwrap();
    let outbox = Arc::new(Mutex::new(Vec::new()));
    client.plugin(Outbox(outbox.clone())).unwrap();
    script.take_calls();

    let report = broadcast.copy(&source).to([1, 2]).start().unwrap().wait().await;
    assert_eq!(report.sent, [1, 2]);
    let outbox = outbox.lock().unwrap();
    assert_eq!(outbox.len(), 2);
    for copy in outbox.iter() {
        assert_eq!(copy.html_text(), "<b>news</b>");
        assert!(copy.reply_markup().is_some());
        assert_eq!(copy.reply_markup(), source.reply_markup());
    }
    assert_eq!(script.calls().len(), 2, "one request for each chat");
}

#[cfg(feature = "unstable-raw")]
#[tokio::test(start_paused = true)]
async fn an_expired_file_reference_is_renewed_once_for_the_whole_job() {
    use vaegram::raw::{Serializable, base, types};
    use vaegram::types::Upload;
    use vaegram::utils::get_peer;

    const FRESH: [u8; 8] = [9; 8];

    let (client, script, broadcast) = bot(Client::scripted(), 1..=7);
    let source = client.send_photo(7, Upload::bytes("a.jpg", b"x")).await.unwrap();
    let size = types::PhotoSize { r#type: "x".into(), w: 800, h: 600, size: 0 };
    let sizes = vec![base::PhotoSize::PhotoSize(Box::new(size))];
    let photo = base::Photo::Photo(Box::new(types::Photo::new(5, 6, FRESH.to_vec(), 1, sizes, 2)));
    let media = types::MessageMediaPhoto { photo: Some(photo), ..Default::default() };
    let message = types::Message {
        media: Some(base::MessageMedia::MessageMediaPhoto(Box::new(media))),
        ..types::Message::new(source.id, get_peer(7), 1, String::new())
    };
    let found = types::messages::Messages {
        messages: vec![base::Message::Message(Box::new(message))],
        topics: Vec::new(),
        chats: Vec::new(),
        users: Vec::new(),
    };
    let found = base::messages::Messages::Messages(Box::new(found)).to_bytes();
    script.on_call("messages.getMessages", move |_| Reply::Raw(found.clone()));
    script.on_call("messages.sendMedia", |call| {
        if call.body().windows(FRESH.len()).any(|bytes| bytes == FRESH) {
            Reply::OkDefault
        } else {
            RpcError::new(400, "FILE_REFERENCE_EXPIRED", None).into()
        }
    });

    let report = broadcast.copy(&source).to(1..=3).start().unwrap().wait().await;
    assert_eq!(report.sent, [1, 2, 3], "{report:?}");
    assert_eq!(script.calls().iter().filter(|call| call.method == "messages.getMessages").count(), 1);
}

#[tokio::test]
async fn a_bad_rate_and_a_handle_without_its_plugin_are_refused() {
    let (client, _recorder) = Client::recording();
    for rate in [0, 31] {
        let refused = client.plugin(Broadcast::new().rate(rate));
        assert!(matches!(refused, Err(Error::InvalidArgument(_))), "{rate}: {refused:?}");
    }
    let unused = Broadcast::new().handle().text("news").to([1]).start();
    assert!(matches!(unused, Err(Error::InvalidArgument(_))), "{unused:?}");
}

/// The texts are the ones in the source of Telegram's Bot API server.
#[cfg(feature = "bot-api")]
#[tokio::test]
async fn bot_api_answers_say_who_is_gone_too() {
    use bot_api_stub::{Stub, error, number};
    use serde_json::Value;

    static ANSWERS: [(i64, &str); 9] = [
        (1, "Forbidden: bot was blocked by the user"),
        (2, "Forbidden: user is deactivated"),
        (3, "Bad Request: chat not found"),
        (4, "Forbidden: bot can't initiate conversation with a user"),
        (-5, "Forbidden: bot was kicked from the group chat"),
        (-6, "Forbidden: the group chat was deleted"),
        (CHANNEL, "Forbidden: bot is not a member of the channel chat"),
        (CHANNEL - 1, "Forbidden: bot was kicked from the supergroup chat"),
        (-7, "Bad Request: not enough rights to send text messages to the chat"),
    ];

    let answer = |call: &bot_api_stub::Call| -> Option<Result<Value, Value>> {
        let chat = number(&call.body["chat_id"]);
        let (_, text) = ANSWERS.iter().find(|(id, _)| call.method == "sendMessage" && *id == chat)?;
        Some(Err(error(if text.starts_with("Forbidden") { 403 } else { 400 }, text)))
    };
    let stub = Stub::with(Vec::new(), Arc::new(answer)).await;
    let client = stub.client("plugin_broadcast").await;
    let plugin = Broadcast::new();
    let broadcast = plugin.handle();
    client.plugin(plugin).unwrap();

    let chats = ANSWERS.iter().map(|(chat, _)| *chat).chain([8]);
    let report = broadcast.text("news").to(chats).start().unwrap().wait().await;
    assert_eq!(report.sent, [8]);
    let mut gone = report.gone.clone();
    gone.sort_unstable();
    assert_eq!(gone, [CHANNEL - 1, CHANNEL, -6, -5, 1, 2, 3, 4]);
    let [(-7, _)] = &report.failed[..] else { panic!("{report:?}") };
}
