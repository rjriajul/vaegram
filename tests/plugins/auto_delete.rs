//! The auto-delete plugin: what goes, when it goes, and what stays.
#![cfg(feature = "plugins")]

use std::time::Duration;

use vaegram::RpcError;
use vaegram::plugins::{AutoDelete, AutoDeleteHandle};
use vaegram::prelude::*;
use vaegram::test::{CallKind, CallRecorder, RecordedCall, TestChat, TestMessage, TestUser};

const MINUTE: Duration = Duration::from_secs(60);
const TWO_DAYS: Duration = Duration::from_secs(48 * 60 * 60);
const GROUP: i64 = -5;
const SUPERGROUP: i64 = -1001111111111;
const OTHER_SUPERGROUP: i64 = -1002222222222;

/// The delete requests: the supergroup named, if one was, and the ids.
fn deletes(calls: Vec<RecordedCall>) -> Vec<(Option<i64>, Vec<i32>)> {
    calls
        .into_iter()
        .filter_map(|call| match call.kind {
            CallKind::DeleteMessages { chat_id, message_ids, .. } => Some((chat_id, message_ids)),
            _ => None,
        })
        .collect()
}

/// Starts `run`, where the plugin does its deleting.
fn run(client: &Client) {
    let client = client.clone();
    tokio::spawn(async move { client.run().await });
}

fn start(plugin: AutoDelete) -> (Client, CallRecorder) {
    let (client, recorder) = Client::recording();
    client.plugin(plugin).unwrap();
    run(&client);
    (client, recorder)
}

async fn wait(seconds: u64) {
    tokio::time::sleep(Duration::from_secs(seconds)).await;
}

fn in_group(text: &str, id: i32) -> TestMessage {
    TestMessage::in_chat(TestChat::group(GROUP), TestUser::new(7), text).id(id)
}

// Sends go in real time: on a paused clock, one that waits on a thread lets the clock jump past the delay.
#[tokio::test]
async fn what_the_bot_sends_in_groups_goes_on_time_in_one_request_per_chat() {
    let (client, recorder) = start(AutoDelete::new().sent_in_groups(MINUTE));
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    client.on_start(move |_| {
        let _ = started.send(());
        async { Ok(()) }
    });
    starts.recv().await.unwrap();
    // Well inside the plugin's first second, so the two of one chat fall due together.
    let first = client.send_message(SUPERGROUP, "a").await.unwrap();
    let second = client.send_message(SUPERGROUP, "b").await.unwrap();
    let other = client.send_message(OTHER_SUPERGROUP, "c").await.unwrap();
    client.send_message(7, "private").await.unwrap();

    tokio::time::pause();
    wait(59).await;
    assert!(deletes(recorder.calls()).is_empty());
    wait(2).await;
    // The second request follows the first one's answer: give it real time.
    tokio::time::resume();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut gone = deletes(recorder.calls());
    gone.sort();
    let expected = [(Some(OTHER_SUPERGROUP), vec![other.id]), (Some(SUPERGROUP), vec![first.id, second.id])];
    assert_eq!(gone, expected);
    tokio::time::pause();
    wait(120).await;
    assert_eq!(deletes(recorder.calls()).len(), 2, "the private chat's message stays");
}

// The captcha plugin's member answers by these buttons, so its question must outlive the delay.
#[tokio::test(start_paused = true)]
async fn a_captcha_question_is_left_for_captcha_to_delete() {
    let (client, recorder) = start(AutoDelete::new().sent_in_groups(MINUTE));
    let button = |data: &str| InlineKeyboardMarkup::new([vec![InlineKeyboardButton::callback("x", data)]]);
    client.send_message(GROUP, "Prove it").reply_markup(button("vg:captcha:7:0000002a:1")).await.unwrap();
    let other = client.send_message(GROUP, "Menu").reply_markup(button("menu:1")).await.unwrap();
    wait(120).await;
    assert_eq!(deletes(recorder.calls()), [(None, vec![other.id])]);
}

#[tokio::test(start_paused = true)]
async fn a_kept_message_stays() {
    let plugin = AutoDelete::new().sent_in_groups(MINUTE);
    let auto_delete = plugin.handle();
    let (client, recorder) = start(plugin);
    let kept = client.send_message(GROUP, "keep me").await.unwrap();
    let other = client.send_message(GROUP, "not me").await.unwrap();
    auto_delete.keep(&kept);
    wait(120).await;
    assert_eq!(deletes(recorder.calls()), [(None, vec![other.id])]);
}

#[tokio::test(start_paused = true)]
async fn users_commands_in_groups_go_and_nothing_else_of_theirs() {
    async fn keep(msg: Message, Dep(auto_delete): Dep<AutoDeleteHandle>) -> Result<()> {
        auto_delete.keep(&msg);
        Ok(())
    }
    let (client, recorder) = start(AutoDelete::new().commands(MINUTE));
    let mut router = Router::new();
    router.message().handle(filters::command("keep"), keep);
    client.include_router(router);

    recorder.feed(in_group("/ping", 10)).await;
    recorder.feed(in_group("hello", 11)).await;
    recorder.feed(in_group("/ping@other_bot", 12)).await;
    recorder.feed(TestMessage::private(7, "/ping").id(13)).await;
    recorder.feed(TestMessage::in_chat(TestChat::channel(9), TestUser::new(7), "/ping").id(14)).await;
    recorder.feed(in_group("/keep", 15)).await;

    wait(59).await;
    assert!(deletes(recorder.calls()).is_empty());
    wait(2).await;
    assert_eq!(deletes(recorder.calls()), [(None, vec![10])]);
}

#[tokio::test(start_paused = true)]
async fn a_handler_names_messages_of_a_private_chat() {
    async fn ping(msg: Message, Dep(auto_delete): Dep<AutoDeleteHandle>) -> Result<()> {
        let pong = msg.reply("pong").await?;
        auto_delete.after(&pong, MINUTE)?;
        auto_delete.after(&msg, MINUTE)?;
        Ok(())
    }
    let (client, recorder) = start(AutoDelete::new());
    let mut router = Router::new();
    router.message().handle(filters::command("ping"), ping);
    client.include_router(router);

    recorder.feed(TestMessage::private(7, "/ping").id(100)).await;
    wait(59).await;
    assert!(deletes(recorder.calls()).is_empty());
    wait(2).await;
    assert_eq!(deletes(recorder.calls()), [(None, vec![100, 101])]);
}

#[tokio::test(start_paused = true)]
async fn without_the_right_to_delete_commands_the_bots_own_messages_still_go() {
    let (client, script) = Client::scripted();
    script.auto_reply(true);
    client.plugin(AutoDelete::new().sent_in_groups(MINUTE).commands(MINUTE)).unwrap();
    run(&client);
    script.fail_next("messages.deleteMessages", RpcError::new(403, "MESSAGE_DELETE_FORBIDDEN", None));

    script.feed(in_group("/ping", 10)).await;
    let pong = client.send_message(GROUP, "pong").await.unwrap();
    wait(61).await;
    assert_eq!(deletes(script.calls()), [(None, vec![10, pong.id]), (None, vec![pong.id])]);

    // The failure stops nothing.
    let later = client.send_message(GROUP, "later").await.unwrap();
    wait(61).await;
    assert_eq!(deletes(script.calls()).last(), Some(&(None, vec![later.id])));
}

#[tokio::test(start_paused = true)]
async fn one_due_sooner_than_those_waiting_goes_on_time() {
    let plugin = AutoDelete::new();
    let auto_delete = plugin.handle();
    let (client, recorder) = start(plugin);
    let slow = client.send_message(GROUP, "slow").await.unwrap();
    let quick = client.send_message(GROUP, "quick").await.unwrap();
    auto_delete.after(&slow, 10 * MINUTE).unwrap();
    // The task sleeps until the first is due by now.
    wait(5).await;
    auto_delete.after(&quick, MINUTE).unwrap();
    wait(62).await;
    assert_eq!(deletes(recorder.calls()), [(None, vec![quick.id])]);
}

#[tokio::test(start_paused = true)]
async fn a_full_queue_deletes_the_message_due_first_early() {
    let plugin = AutoDelete::new();
    let auto_delete = plugin.handle();
    let (client, recorder) = start(plugin);
    let mut message = client.send_message(GROUP, "x").await.unwrap();
    for id in 1..=10_001 {
        message.id = id;
        auto_delete.after(&message, 60 * MINUTE).unwrap();
    }
    wait(1).await;
    assert_eq!(deletes(recorder.calls()), [(None, vec![1])]);
}

#[tokio::test]
async fn a_delay_past_what_telegram_allows_is_refused() {
    let (client, _recorder) = Client::recording();
    for plugin in [AutoDelete::new().sent_in_groups(TWO_DAYS), AutoDelete::new().commands(TWO_DAYS)] {
        assert!(matches!(client.plugin(plugin), Err(Error::InvalidArgument(_))));
    }
    let message = client.send_message(GROUP, "x").await.unwrap();
    let auto_delete = AutoDelete::new().handle();
    assert!(matches!(auto_delete.after(&message, TWO_DAYS), Err(Error::InvalidArgument(_))));
}

// A channel's direct messages are one person's chat with it, though Telegram calls the chat a supergroup.
#[cfg(feature = "unstable-raw")]
#[tokio::test(start_paused = true)]
async fn a_command_in_a_channels_direct_messages_stays() {
    use vaegram::raw::{base, types};
    use vaegram::test::TestUpdate;
    use vaegram::utils::{get_channel_id, get_peer};

    let (_client, recorder) = start(AutoDelete::new().commands(MINUTE));
    for (id, monoforum) in [(10, true), (11, false)] {
        let channel = types::Channel {
            megagroup: true,
            monoforum,
            access_hash: Some(1),
            ..types::Channel::new(i64::from(id), "Chat".into(), base::ChatPhoto::ChatPhotoEmpty, 0)
        };
        let message = types::Message {
            from_id: Some(get_peer(7)),
            saved_peer_id: monoforum.then(|| get_peer(7)),
            ..types::Message::new(id, get_peer(get_channel_id(i64::from(id))), 1, "/ping".into())
        };
        let message = base::Message::Message(Box::new(message));
        let new = types::UpdateNewChannelMessage { message, pts: 1, pts_count: 0 };
        let updates = types::Updates {
            updates: vec![base::Update::UpdateNewChannelMessage(Box::new(new))],
            users: Vec::new(),
            chats: vec![base::Chat::Channel(Box::new(channel))],
            date: 1,
            seq: 0,
        };
        recorder.feed(TestUpdate::Raw(base::Updates::Updates(Box::new(updates)))).await;
    }
    wait(120).await;
    assert_eq!(deletes(recorder.calls()), [(Some(get_channel_id(11)), vec![11])]);
}

// A scheduled message's id counts apart from the chat's, so deleting by it would take another message.
#[cfg(feature = "unstable-raw")]
#[tokio::test(start_paused = true)]
async fn a_scheduled_message_is_never_queued() {
    use vaegram::raw::{Serializable, base, types};
    use vaegram::test::Reply;
    use vaegram::utils::get_peer;

    let (client, script) = Client::scripted();
    script.auto_reply(true);
    let plugin = AutoDelete::new().sent_in_groups(MINUTE);
    let auto_delete = plugin.handle();
    client.plugin(plugin).unwrap();
    run(&client);

    let message = types::Message::new(10, get_peer(GROUP), 2_000_000_000, "later".into());
    let message = base::Message::Message(Box::new(message));
    let update = types::UpdateNewScheduledMessage { message };
    let updates = types::Updates {
        updates: vec![base::Update::UpdateNewScheduledMessage(Box::new(update))],
        users: Vec::new(),
        chats: Vec::new(),
        date: 0,
        seq: 0,
    };
    let answer = base::Updates::Updates(Box::new(updates)).to_bytes();
    script.reply_next("messages.sendMessage", Reply::Raw(answer));
    let sent = client.send_message(GROUP, "later").schedule_date(2_000_000_000).await.unwrap();
    auto_delete.after(&sent, MINUTE).unwrap();

    wait(120).await;
    assert!(deletes(script.calls()).is_empty());
}
