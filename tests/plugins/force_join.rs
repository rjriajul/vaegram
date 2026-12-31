//! The force join plugin: who is held, who gets through, and what the "I joined" button does.
#![cfg(feature = "plugins")]
// A member's answer is scripted as TL bytes.
#![cfg(feature = "unstable-raw")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use vaegram::RpcError;
use vaegram::handlers::HandlerError;
use vaegram::plugins::{FloodLimit, ForceJoin, Plugin, Setup};
use vaegram::prelude::*;
use vaegram::raw::{Serializable, base, types};
use vaegram::test::{
    CallKind, Reply, Script, TestBuilder, TestCallbackQuery, TestChat, TestMessage, TestUpdate, TestUser,
};

const USER: i64 = 7;
const CHECK: &str = "vg:force_join:check";
const PROMPT: &str = "join first";
const NEWS_LINK: &str = "https://t.me/+news";
const ROOM_LINK: &str = "https://t.me/+room";

fn news() -> TestChat {
    TestChat::channel(9).username("my_channel")
}

fn room() -> TestChat {
    TestChat::supergroup(10)
}

fn member() -> Reply {
    let participant = types::ChannelParticipant { user_id: USER, date: 0, subscription_until_date: None, rank: None };
    let participant = base::ChannelParticipant::ChannelParticipant(Box::new(participant));
    let found = types::channels::ChannelParticipant { participant, chats: Vec::new(), users: Vec::new() };
    Reply::Raw(base::channels::ChannelParticipant::ChannelParticipant(Box::new(found)).to_bytes())
}

fn outsider() -> Reply {
    RpcError::new(400, "USER_NOT_PARTICIPANT", None).into()
}

/// The answers to the next membership checks, in the order the chats are listed.
fn next_checks(script: &Script, answers: impl IntoIterator<Item = Reply>) {
    for answer in answers {
        script.reply_next("channels.getParticipant", answer);
    }
}

/// A bot with `plugin` that answers every message it gets with "served".
fn bot(plugin: ForceJoin) -> (Client, Script) {
    let (client, script) = Client::scripted();
    script.auto_reply(true).know_chat(news()).know_chat(room());
    client.plugin(plugin.text(PROMPT)).unwrap();
    client.on_message(filters::all(), |msg| async move { msg.reply("served").await });
    (client, script)
}

fn checks(script: &Script) -> usize {
    script.calls().iter().filter(|call| call.method == "channels.getParticipant").count()
}

/// The alerts that answered presses.
fn alerts(script: &Script) -> usize {
    let alert = |kind: &CallKind| matches!(kind, CallKind::AnswerCallbackQuery { alert: true, .. });
    script.calls().iter().filter(|call| alert(&call.kind)).count()
}

fn edited(script: &Script) -> Vec<i32> {
    let edit = |kind: &CallKind| match kind {
        CallKind::EditMessage { message_id, .. } => Some(*message_id),
        _ => None,
    };
    script.calls().iter().filter_map(|call| edit(&call.kind)).collect()
}

#[tokio::test(start_paused = true)]
async fn a_stranger_is_held_joins_presses_and_gets_through() {
    let (_client, script) = bot(ForceJoin::new(["@my_channel"]));
    next_checks(&script, [outsider()]);
    script.reply_next("messages.sendMessage", Reply::SentMessage { id: 50 });
    script.feed(TestMessage::private(USER, "hi")).await;
    assert_eq!(script.sent_texts(USER), [PROMPT]);

    script.take_calls();
    next_checks(&script, [member()]);
    script.feed(TestCallbackQuery::new(USER, USER, 50, CHECK)).await;
    assert_eq!(edited(&script), [50]);
    assert_eq!(alerts(&script), 0);

    script.take_calls();
    script.feed(TestMessage::private(USER, "hi")).await;
    assert_eq!(script.sent_texts(USER), ["served"]);
    assert_eq!(checks(&script), 0, "a member was checked again at once");

    // Remembered only for a while: leaving the channel is noticed.
    tokio::time::sleep(Duration::from_secs(11 * 60)).await;
    script.take_calls();
    next_checks(&script, [outsider()]);
    script.feed(TestMessage::private(USER, "hi")).await;
    assert_eq!(script.sent_texts(USER), [PROMPT]);
}

#[tokio::test(start_paused = true)]
async fn what_it_holds_leaves_the_chats_flood_limit_and_its_notice_to_members() {
    const STRANGER: i64 = 8;
    let (client, script) = bot(ForceJoin::new(["@my_channel"]).groups(true));
    client.plugin(FloodLimit::per_chat(2).on_limit("Slow down")).unwrap();
    let pressed = Arc::new(Mutex::new(Vec::new()));
    let log = pressed.clone();
    client.on_callback_query(filters::all(), move |press| {
        log.lock().unwrap().push(press.from_user.id);
        async { Ok(()) }
    });
    let group = TestChat::supergroup(20);
    script.know_chat(group.clone());
    next_checks(&script, [outsider(), member()]);
    for user in [STRANGER, STRANGER, STRANGER, USER, USER] {
        script.feed(TestCallbackQuery::new(user, group.id(), 50, "menu")).await;
    }
    assert_eq!(*pressed.lock().unwrap(), [USER]);
    // The member's second press is over the limit, and the notice is still there for it.
    let notice =
        |kind: &CallKind| matches!(kind, CallKind::AnswerCallbackQuery { text: Some(text), .. } if text == "Slow down");
    assert_eq!(script.calls().iter().filter(|call| notice(&call.kind)).count(), 1);
    assert_eq!(alerts(&script), 3);
}

#[tokio::test(start_paused = true)]
async fn the_joined_button_works_right_after_a_flood_of_held_messages() {
    let (client, script) = bot(ForceJoin::new(["@my_channel"]));
    client.plugin(FloodLimit::per_user(3)).unwrap();
    next_checks(&script, [outsider(), member()]);
    script.reply_next("messages.sendMessage", Reply::SentMessage { id: 50 });
    for _ in 0..5 {
        script.feed(TestMessage::private(USER, "hi")).await;
    }
    script.feed(TestCallbackQuery::new(USER, USER, 50, CHECK)).await;
    assert_eq!(edited(&script), [50]);
    script.feed(TestMessage::private(USER, "hi")).await;
    assert_eq!(script.sent_texts(USER), [PROMPT, "served"]);
}

#[tokio::test(start_paused = true)]
async fn the_joined_button_works_right_after_a_flood_of_held_presses_in_private() {
    let (client, script) = bot(ForceJoin::new(["@my_channel"]));
    client.plugin(FloodLimit::per_user(2)).unwrap();
    next_checks(&script, [outsider(), member()]);
    script.reply_next("messages.sendMessage", Reply::SentMessage { id: 50 });
    for _ in 0..4 {
        script.feed(TestCallbackQuery::new(USER, USER, 40, "old")).await;
    }
    assert_eq!(alerts(&script), 4, "every held press is told why");
    script.feed(TestCallbackQuery::new(USER, USER, 50, CHECK)).await;
    assert_eq!(edited(&script), [50]);
}

#[tokio::test(start_paused = true)]
async fn a_business_press_passes_even_from_someone_just_held() {
    let (client, script) = bot(ForceJoin::new(["@my_channel"]));
    let pressed = Arc::new(Mutex::new(0));
    let count = pressed.clone();
    client.on_callback_query(filters::all(), move |_| {
        *count.lock().unwrap() += 1;
        async { Ok(()) }
    });
    next_checks(&script, [outsider()]);
    script.feed(TestMessage::private(USER, "hi")).await;
    assert_eq!(script.sent_texts(USER), [PROMPT]);

    let message = types::Message::new(40, vaegram::utils::get_peer(USER), 1, "menu".to_owned());
    let press = types::UpdateBusinessBotCallbackQuery {
        query_id: 1,
        user_id: USER,
        connection_id: "connection".to_owned(),
        message: base::Message::Message(Box::new(message)),
        reply_to_message: None,
        chat_instance: 0,
        data: Some(b"old".to_vec()),
    };
    let update = base::Update::UpdateBusinessBotCallbackQuery(Box::new(press));
    let short = base::Updates::UpdateShort(Box::new(types::UpdateShort { update, date: 0 }));
    script.feed(TestUpdate::Raw(short)).await;
    assert_eq!(*pressed.lock().unwrap(), 1);
    assert_eq!((checks(&script), alerts(&script)), (1, 0));
}

#[tokio::test(start_paused = true)]
async fn a_message_sent_right_after_the_joined_button_is_served() {
    let (client, script) = TestBuilder::new().ordered(true).scripted();
    script.auto_reply(true).know_chat(news());
    client.plugin(ForceJoin::new(["@my_channel"]).text(PROMPT)).unwrap();
    client.on_message(filters::all(), |msg| async move { msg.reply("served").await });
    next_checks(&script, [outsider(), member()]);
    script.reply_next("messages.sendMessage", Reply::SentMessage { id: 50 });
    script.feed(TestMessage::private(USER, "hi")).await;

    // It arrives while the press is still being checked.
    let recorder = script.recorder();
    recorder.dispatch(TestCallbackQuery::new(USER, USER, 50, CHECK)).await;
    recorder.dispatch(TestMessage::private(USER, "/start")).await;
    recorder.settle().await;
    assert_eq!(script.sent_texts(USER), [PROMPT, "served"]);
}

#[tokio::test(start_paused = true)]
async fn a_lie_is_refused_and_the_prompt_is_not_repeated_for_each_update() {
    let (_client, script) = bot(ForceJoin::new(["@my_channel"]));
    next_checks(&script, [outsider(), outsider(), outsider()]);
    script.reply_next("messages.sendMessage", Reply::SentMessage { id: 50 });
    script.feed(TestMessage::private(USER, "hi")).await;
    script.feed(TestCallbackQuery::new(USER, USER, 50, CHECK)).await;
    assert_eq!(alerts(&script), 1);
    assert!(edited(&script).is_empty());
    script.feed(TestMessage::private(USER, "let me in")).await;
    assert_eq!(script.sent_texts(USER), [PROMPT]);

    tokio::time::sleep(Duration::from_secs(31)).await;
    next_checks(&script, [outsider()]);
    script.feed(TestMessage::private(USER, "hello?")).await;
    assert_eq!(script.sent_texts(USER), [PROMPT, PROMPT]);
}

#[tokio::test]
async fn with_two_chats_the_one_still_missing_holds_the_user() {
    let plugin = ForceJoin::new([(news().id(), NEWS_LINK, "News")]).chat((room().id(), ROOM_LINK, "Room"));
    let (_client, script) = bot(plugin);
    next_checks(&script, [member(), outsider()]);
    script.reply_next("messages.sendMessage", Reply::SentMessage { id: 50 });
    script.feed(TestMessage::private(USER, "hi")).await;
    assert_eq!(script.sent_texts(USER), [PROMPT]);
    let calls = script.calls();
    let prompt = calls.iter().find(|call| call.method == "messages.sendMessage").unwrap();
    let has = |link: &str| prompt.body().windows(link.len()).any(|part| part == link.as_bytes());
    assert!(has(ROOM_LINK) && !has(NEWS_LINK), "the buttons are for the chats still to join");

    script.take_calls();
    next_checks(&script, [member(), member()]);
    script.feed(TestCallbackQuery::new(USER, USER, 50, CHECK)).await;
    assert_eq!(edited(&script), [50]);
    script.feed(TestMessage::private(USER, "hi")).await;
    assert_eq!(script.sent_texts(USER), ["served"]);
}

#[tokio::test]
async fn another_user_cannot_press_the_button_for_someone() {
    let (_client, script) = bot(ForceJoin::new(["@my_channel"]).groups(true));
    let group = TestChat::supergroup(20);
    next_checks(&script, [outsider()]);
    script.reply_next("messages.sendMessage", Reply::SentMessage { id: 50 });
    script.feed(TestMessage::in_chat(group.clone(), TestUser::new(USER), "hi")).await;
    assert_eq!(script.sent_texts(group.id()), [PROMPT]);

    script.take_calls();
    script.feed(TestCallbackQuery::new(8, group.id(), 50, CHECK)).await;
    assert_eq!(alerts(&script), 1);
    assert!(edited(&script).is_empty());
    assert_eq!(checks(&script), 0);
}

#[tokio::test]
async fn exempt_users_and_groups_are_not_checked() {
    let (_client, script) = bot(ForceJoin::new(["@my_channel"]).exempt([USER]));
    script.feed(TestMessage::private(USER, "hi")).await;
    let group = TestChat::supergroup(20);
    script.feed(TestMessage::in_chat(group.clone(), TestUser::new(8), "hi")).await;
    assert_eq!(script.sent_texts(USER), ["served"]);
    assert_eq!(script.sent_texts(group.id()), ["served"]);
    assert_eq!(checks(&script), 0);
}

#[tokio::test]
async fn bots_and_payments_are_not_checked() {
    let (_client, script) = bot(ForceJoin::new(["@my_channel"]).groups(true));
    let group = TestChat::supergroup(20);
    script.feed(TestMessage::in_chat(group.clone(), TestUser::new(8).bot(true), "hi")).await;
    script.feed(TestMessage::successful_payment(USER, "XTR", 5, "order", "charge")).await;
    assert_eq!(script.sent_texts(group.id()), ["served"]);
    assert_eq!(script.sent_texts(USER), ["served"]);
    assert_eq!(checks(&script), 0);
}

#[tokio::test(start_paused = true)]
async fn a_refused_check_lets_the_user_through_and_is_reported_once_an_hour() {
    let (client, script) = bot(ForceJoin::new(["@my_channel"]));
    let reported = Arc::new(Mutex::new(Vec::new()));
    let log = reported.clone();
    client.on_error(move |e: HandlerError| {
        log.lock().unwrap().push(e.error.is("CHAT_ADMIN_REQUIRED"));
        async {}
    });
    script.on_call("channels.getParticipant", |_| RpcError::new(400, "CHAT_ADMIN_REQUIRED", None).into());
    script.feed(TestMessage::private(USER, "one")).await;
    script.feed(TestMessage::private(USER, "two")).await;
    assert_eq!(script.sent_texts(USER), ["served", "served"]);
    assert_eq!(*reported.lock().unwrap(), [true]);

    tokio::time::sleep(Duration::from_secs(60 * 60 + 1)).await;
    script.feed(TestMessage::private(USER, "three")).await;
    assert_eq!(*reported.lock().unwrap(), [true, true]);
}

#[tokio::test]
async fn a_strangers_inline_query_reaches_no_handler() {
    let (client, script) = bot(ForceJoin::new(["@my_channel"]));
    let asked = Arc::new(Mutex::new(0));
    let count = asked.clone();
    client.on_inline_query(filters::all(), move |_| {
        *count.lock().unwrap() += 1;
        async { Ok(()) }
    });
    script.know_user(TestUser::new(USER));
    next_checks(&script, [outsider()]);
    let query = types::UpdateBotInlineQuery::new(1, USER, "q".to_owned(), String::new());
    let update = base::Update::UpdateBotInlineQuery(Box::new(query));
    let short = base::Updates::UpdateShort(Box::new(types::UpdateShort { update, date: 0 }));
    script.feed(TestUpdate::Raw(short)).await;
    assert_eq!(*asked.lock().unwrap(), 0);
    assert!(script.calls().iter().any(|call| call.method == "messages.setInlineBotResults"));
}

#[tokio::test]
async fn a_captcha_button_gets_past_someone_who_has_not_joined() {
    /// Has the captcha's name, but leaves its presses to the handler here.
    struct Stand;
    impl Plugin for Stand {
        fn name(&self) -> &str {
            "captcha"
        }
        fn install(self, _: &mut Setup) -> Result<()> {
            Ok(())
        }
    }
    let (client, script) = bot(ForceJoin::new(["@my_channel"]).groups(true));
    client.plugin(Stand).unwrap();
    let pressed = Arc::new(Mutex::new(0));
    let count = pressed.clone();
    client.on_callback_query(filters::all(), move |_| {
        *count.lock().unwrap() += 1;
        async { Ok(()) }
    });
    let group = TestChat::supergroup(20);
    script.know_chat(group.clone());
    script.feed(TestCallbackQuery::new(USER, group.id(), 50, "vg:captcha:7:00000000:1")).await;
    assert_eq!(*pressed.lock().unwrap(), 1);
    assert_eq!(checks(&script), 0);
    assert_eq!(alerts(&script), 0);
}

#[tokio::test]
async fn a_group_the_bot_cannot_write_in_is_reported_once() {
    let (client, script) = bot(ForceJoin::new(["@my_channel"]).groups(true));
    let reported = Arc::new(Mutex::new(0));
    let count = reported.clone();
    client.on_error(move |_| {
        *count.lock().unwrap() += 1;
        async {}
    });
    let group = TestChat::supergroup(20);
    script.on_call("channels.getParticipant", |_| outsider());
    script.on_call("messages.sendMessage", |_| RpcError::new(403, "CHAT_WRITE_FORBIDDEN", None).into());
    for user in [USER, USER, 8] {
        script.feed(TestMessage::in_chat(group.clone(), TestUser::new(user), "hi")).await;
    }
    assert_eq!(*reported.lock().unwrap(), 1);
    // A message that never arrived doesn't count as told: it is tried again.
    assert_eq!(script.sent_texts(group.id()).len(), 3);
}

#[tokio::test]
async fn someone_told_in_a_group_is_told_again_in_private() {
    let (_client, script) = bot(ForceJoin::new(["@my_channel"]).groups(true));
    let group = TestChat::supergroup(20);
    next_checks(&script, [outsider()]);
    script.feed(TestMessage::in_chat(group.clone(), TestUser::new(USER), "hi")).await;
    script.feed(TestMessage::private(USER, "/start")).await;
    assert_eq!(script.sent_texts(group.id()), [PROMPT]);
    assert_eq!(script.sent_texts(USER), [PROMPT]);
    assert_eq!(checks(&script), 1, "a user just found missing was checked again");
}

#[tokio::test]
async fn settings_that_cannot_work_are_refused() {
    let (client, _script) = Client::scripted();
    let no_chats = ForceJoin::new(Vec::<&str>::new());
    let private_as_name = ForceJoin::new(["-1001234567890"]);
    let user_id = ForceJoin::new([(USER, NEWS_LINK, "News")]);
    for plugin in [no_chats, private_as_name, user_id] {
        assert!(matches!(client.plugin(plugin), Err(Error::InvalidArgument(_))));
    }
}
