//! The flood limit plugin: who is dropped, who still gets through, and what a dropped user sees.
#![cfg(feature = "plugins")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use vaegram::errors::RpcError;
use vaegram::plugins::{FloodLimit, LimitInfo, Plugin, Setup};
use vaegram::prelude::*;
use vaegram::test::{
    CallKind, CallRecorder, TestBuilder, TestCallbackQuery, TestChat, TestMessage, TestUpdate, TestUser,
};

const WINDOW: Duration = Duration::from_secs(3);

type Log = Arc<Mutex<Vec<String>>>;

/// Logs the text of every message a handler gets.
fn log_messages(client: &Client) -> Log {
    let log = Log::default();
    let seen = log.clone();
    client.on_message(filters::all(), move |msg| {
        seen.lock().unwrap().push(msg.text().to_owned());
        async { Ok(()) }
    });
    log
}

fn take(log: &Log) -> Vec<String> {
    std::mem::take(&mut *log.lock().unwrap())
}

fn in_group(group: i64, user: i64, text: &str) -> TestMessage {
    TestMessage::in_chat(TestChat::group(group), TestUser::new(user), text)
}

/// The answers to button presses, as query id and text.
fn answers(recorder: &CallRecorder) -> Vec<(i64, Option<String>)> {
    let answer = |kind: CallKind| match kind {
        CallKind::AnswerCallbackQuery { query_id, text, .. } => Some((query_id, text)),
        _ => None,
    };
    recorder.calls().into_iter().filter_map(|call| answer(call.kind)).collect()
}

#[tokio::test(start_paused = true)]
async fn a_flooding_user_is_dropped_alone_until_the_window_reopens() {
    let (client, recorder) = Client::recording();
    client.plugin(FloodLimit::per_user(2).per(WINDOW)).unwrap();
    let log = log_messages(&client);

    for text in ["1", "2", "3"] {
        recorder.feed(in_group(7, 1, text)).await;
    }
    recorder.feed(in_group(7, 2, "other user")).await;
    // The limit is the user's, so another chat doesn't get around it.
    recorder.feed(TestMessage::private(1, "in private")).await;
    assert_eq!(take(&log), ["1", "2", "other user"]);

    tokio::time::advance(WINDOW - Duration::from_millis(1)).await;
    recorder.feed(in_group(7, 1, "too early")).await;
    assert!(take(&log).is_empty());
    tokio::time::advance(Duration::from_millis(1)).await;
    recorder.feed(in_group(7, 1, "again")).await;
    assert_eq!(take(&log), ["again"]);
    assert!(recorder.calls().is_empty(), "without a notice the bot says nothing");
}

#[tokio::test(start_paused = true)]
async fn the_notice_comes_once_per_window_as_it_was_written() {
    let (client, recorder) = TestBuilder::new().parse_mode(ParseMode::Html).recording();
    client.plugin(FloodLimit::per_user(1).per(WINDOW).on_limit("Wait <b>3</b> s")).unwrap();
    log_messages(&client);

    for _ in 0..4 {
        recorder.feed(TestMessage::private(1, "hi")).await;
    }
    assert_eq!(recorder.sent_texts(1), ["Wait <b>3</b> s"]);
    tokio::time::advance(WINDOW).await;
    for _ in 0..3 {
        recorder.feed(TestMessage::private(1, "hi")).await;
    }
    assert_eq!(recorder.sent_texts(1).len(), 2);
}

#[tokio::test(start_paused = true)]
async fn every_dropped_press_is_answered_and_the_first_shows_the_notice() {
    let (client, recorder) = Client::recording();
    client.plugin(FloodLimit::per_user(1).on_limit("Slow down")).unwrap();
    let log = Log::default();
    let pressed = log.clone();
    client.on_callback_query(filters::all(), move |query| {
        pressed.lock().unwrap().push(query.data.clone());
        async { Ok(()) }
    });

    for id in 1..=3 {
        recorder.feed(TestCallbackQuery::new(1, -7, 5, format!("press {id}")).query_id(id)).await;
    }
    assert_eq!(take(&log), ["press 1"]);
    assert_eq!(answers(&recorder), [(2, Some("Slow down".to_owned())), (3, None)]);
    assert!(recorder.sent_texts(-7).is_empty());
}

#[tokio::test(start_paused = true)]
async fn captcha_presses_pass_a_full_window_and_do_not_fill_it() {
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
    let captcha = "vg:captcha:1:00000001:0";
    // Without the plugin, anyone could make such data up to get around the limit.
    for (installed, passed) in [(true, vec![captcha, captcha, "menu", captcha]), (false, vec![captcha])] {
        let (client, recorder) = Client::recording();
        client.plugin(FloodLimit::per_chat(1)).unwrap();
        if installed {
            client.plugin(Stand).unwrap();
        }
        let log = Log::default();
        let pressed = log.clone();
        client.on_callback_query(filters::all(), move |query| {
            pressed.lock().unwrap().push(query.data.clone());
            async { Ok(()) }
        });
        for data in [captcha, captcha, "menu", "menu", captcha] {
            recorder.feed(TestCallbackQuery::new(1, -7, 5, data)).await;
        }
        assert_eq!(take(&log), passed, "installed: {installed}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_notice_or_answer_is_no_error_and_the_update_stays_dropped() {
    let (client, script) = Client::scripted();
    script.auto_reply(true);
    script.on_call("messages.sendMessage", |_| RpcError::new(403, "CHAT_WRITE_FORBIDDEN", None).into());
    script.on_call("messages.setBotCallbackAnswer", |_| RpcError::new(400, "QUERY_ID_INVALID", None).into());
    client.plugin(FloodLimit::per_user(1).on_limit("Slow down")).unwrap();
    let log = log_messages(&client);
    let (pressed, failed) = (log.clone(), log.clone());
    client.on_callback_query(filters::all(), move |_| {
        pressed.lock().unwrap().push("press".to_owned());
        async { Ok(()) }
    });
    client.on_error(move |e| {
        failed.lock().unwrap().push(e.error.to_string());
        async {}
    });

    for text in ["a", "b", "c"] {
        script.feed(in_group(7, 1, text)).await;
    }
    script.feed(TestCallbackQuery::new(1, -7, 5, "go")).await;
    assert_eq!(take(&log), ["a"]);
    let methods: Vec<_> = script.calls().iter().map(|call| call.method).collect();
    assert_eq!(methods, ["messages.sendMessage", "messages.setBotCallbackAnswer"]);
}

#[tokio::test(start_paused = true)]
async fn per_chat_counts_everyone_in_the_chat_and_chats_apart() {
    let (client, recorder) = Client::recording();
    client.plugin(FloodLimit::per_chat(2)).unwrap();
    let log = log_messages(&client);
    for (group, user, text) in [(7, 1, "a"), (7, 2, "b"), (7, 3, "c"), (8, 1, "d")] {
        recorder.feed(in_group(group, user, text)).await;
    }
    assert_eq!(take(&log), ["a", "b", "d"]);
}

#[tokio::test(start_paused = true)]
async fn per_user_in_chat_counts_each_user_in_each_chat() {
    let (client, recorder) = Client::recording();
    client.plugin(FloodLimit::per_user_in_chat(1)).unwrap();
    let log = log_messages(&client);
    for (group, user, text) in [(7, 1, "a"), (7, 1, "b"), (7, 2, "c"), (8, 1, "d")] {
        recorder.feed(in_group(group, user, text)).await;
    }
    assert_eq!(take(&log), ["a", "c", "d"]);
}

#[tokio::test(start_paused = true)]
async fn limits_of_two_kinds_hold_together() {
    let (client, recorder) = Client::recording();
    client.plugin(FloodLimit::per_user(1)).unwrap();
    client.plugin(FloodLimit::per_chat(2)).unwrap();
    let log = log_messages(&client);
    // User 1's second message is dropped by the first limit, so it doesn't use up the chat's.
    for (user, text) in [(1, "a"), (1, "b"), (2, "c"), (3, "d")] {
        recorder.feed(in_group(7, user, text)).await;
    }
    assert_eq!(take(&log), ["a", "c"]);
}

#[tokio::test(start_paused = true)]
async fn what_one_limit_drops_with_an_answer_does_not_fill_the_next() {
    let (client, recorder) = Client::recording();
    client.plugin(FloodLimit::per_user(1).on_limit("Slow down")).unwrap();
    client.plugin(FloodLimit::per_chat(2)).unwrap();
    let log = Log::default();
    let pressed = log.clone();
    client.on_callback_query(filters::all(), move |query| {
        pressed.lock().unwrap().push(query.data.clone());
        async { Ok(()) }
    });
    for (id, (user, data)) in (1..).zip([(1, "a"), (1, "b"), (1, "c"), (2, "d"), (1, "e"), (3, "f")]) {
        recorder.feed(TestCallbackQuery::new(user, -7, 5, data).query_id(id)).await;
    }
    assert_eq!(take(&log), ["a", "d"]);
    // The full chat limit doesn't keep the first limit from answering press 5.
    assert_eq!(answers(&recorder), [(2, Some("Slow down".to_owned())), (3, None), (5, None), (6, None)]);
}

#[tokio::test(start_paused = true)]
async fn handlers_see_what_is_left_and_exempt_users_are_never_dropped() {
    let (client, recorder) = Client::recording();
    client.plugin(FloodLimit::per_user(2).per(WINDOW).exempt([9])).unwrap();
    let mut router = Router::new();
    router.message().handle(filters::all(), |msg: Message, Dep(limit): Dep<LimitInfo>| async move {
        msg.reply(format!("{} left, {} s", limit.remaining, limit.reset.as_secs())).await
    });
    client.include_router(router);

    recorder.feed(TestMessage::private(1, "hi")).await;
    tokio::time::advance(Duration::from_secs(1)).await;
    recorder.feed(TestMessage::private(1, "hi")).await;
    assert_eq!(recorder.sent_texts(1), ["1 left, 3 s", "0 left, 2 s"]);
    for _ in 0..3 {
        recorder.feed(TestMessage::private(9, "hi")).await;
    }
    assert_eq!(recorder.sent_texts(9), ["2 left, 0 s"; 3]);
}

#[tokio::test(start_paused = true)]
async fn edits_and_payments_are_neither_counted_nor_dropped() {
    let (client, recorder) = Client::recording();
    client.plugin(FloodLimit::per_user(1)).unwrap();
    let log = Log::default();
    let (new, edited) = (log.clone(), log.clone());
    client.on_message(filters::all(), move |msg| {
        let line = if msg.service.is_some() { "payment" } else { msg.text() };
        new.lock().unwrap().push(line.to_owned());
        async { Ok(()) }
    });
    client.on_edited_message(filters::all(), move |msg| {
        edited.lock().unwrap().push(msg.text().to_owned());
        async { Ok(()) }
    });

    let edit = || TestUpdate::EditedMessage(TestMessage::private(1, "edit").id(1));
    let payment = || TestMessage::successful_payment(1, "XTR", 5, "order", "charge");
    recorder.feed(edit()).await;
    recorder.feed(payment()).await;
    recorder.feed(TestMessage::private(1, "hi")).await;
    recorder.feed(TestMessage::private(1, "dropped")).await;
    recorder.feed(edit()).await;
    recorder.feed(payment()).await;
    assert_eq!(take(&log), ["edit", "payment", "hi", "edit", "payment"]);
}

#[tokio::test]
async fn settings_that_cannot_work_are_refused() {
    let (client, _recorder) = Client::recording();
    let bad = [
        FloodLimit::per_user(0),
        FloodLimit::per_user(1).per(Duration::ZERO),
        FloodLimit::per_user(1).on_limit(" "),
        FloodLimit::per_user(1).on_limit("é".repeat(201)),
    ];
    for plugin in bad {
        assert!(matches!(client.plugin(plugin), Err(Error::InvalidArgument(_))));
    }
    client.plugin(FloodLimit::per_user(1).on_limit("é".repeat(200))).unwrap();
}

/// Updates the kit has no builder for.
#[cfg(feature = "unstable-raw")]
mod raw {
    use vaegram::raw::{base, types};
    use vaegram::utils::{get_channel_id, get_peer};

    use super::*;

    fn update(update: base::Update) -> TestUpdate {
        let (updates, users, chats) = (vec![update], Vec::new(), Vec::new());
        TestUpdate::Raw(base::Updates::Updates(Box::new(types::Updates { updates, users, chats, date: 1, seq: 0 })))
    }

    /// A message in the private chat with user 1.
    fn message(id: i32, from: Option<i64>, album: Option<i64>, text: &str) -> base::Message {
        base::Message::Message(Box::new(types::Message {
            from_id: from.map(get_peer),
            grouped_id: album,
            ..types::Message::new(id, get_peer(1), 1, text.to_owned())
        }))
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_inline_query_gets_no_answer() {
        let (client, recorder) = Client::recording();
        client.plugin(FloodLimit::per_user(1).on_limit("Slow down")).unwrap();
        let log = Log::default();
        let asked = log.clone();
        client.on_inline_query(filters::all(), move |query| {
            asked.lock().unwrap().push(query.query.clone());
            async { Ok(()) }
        });
        for (id, text) in [(1, "a"), (2, "ab")] {
            let query = types::UpdateBotInlineQuery::new(id, 1, text.to_owned(), String::new());
            recorder.feed(update(base::Update::UpdateBotInlineQuery(Box::new(query)))).await;
        }
        assert_eq!(take(&log), ["a"]);
        assert!(recorder.calls().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_album_counts_once_and_is_never_cut_in_half() {
        let (client, recorder) = Client::recording();
        client.plugin(FloodLimit::per_user(2)).unwrap();
        let log = log_messages(&client);
        let sent = [(Some(5), "a1"), (Some(5), "a2"), (None, "b"), (Some(5), "a3"), (Some(6), "c1"), (Some(6), "c2")];
        for (id, (album, text)) in (1..).zip(sent) {
            let new = types::UpdateNewMessage { message: message(id, None, album, text), pts: 1, pts_count: 0 };
            recorder.feed(update(base::Update::UpdateNewMessage(Box::new(new)))).await;
        }
        assert_eq!(take(&log), ["a1", "a2", "b", "a3"]);
    }

    #[tokio::test(start_paused = true)]
    async fn writing_as_a_channel_counts_but_anonymous_admins_and_linked_posts_do_not() {
        let (client, recorder) = Client::recording();
        client.plugin(FloodLimit::per_user(1)).unwrap();
        let log = log_messages(&client);
        let (group, other_group, channel) = (get_channel_id(5), get_channel_id(6), get_channel_id(3));
        let linked = types::MessageFwdHeader {
            from_id: Some(get_peer(channel)),
            channel_post: Some(77),
            saved_from_peer: Some(get_peer(channel)),
            saved_from_msg_id: Some(77),
            ..types::MessageFwdHeader::new(1)
        };
        let sent = [
            (group, channel, false, "as channel"),
            (group, channel, false, "dropped"),
            (other_group, channel, false, "dropped too"),
            (group, group, false, "admin 1"),
            (group, group, false, "admin 2"),
            (group, channel, true, "linked post"),
        ];
        for (id, (chat, from, forwarded, text)) in (1..).zip(sent) {
            let message = base::Message::Message(Box::new(types::Message {
                from_id: Some(get_peer(from)),
                fwd_from: forwarded.then(|| base::MessageFwdHeader::MessageFwdHeader(Box::new(linked.clone()))),
                ..types::Message::new(id, get_peer(chat), 1, text.to_owned())
            }));
            let new = types::UpdateNewChannelMessage { message, pts: 1, pts_count: 0 };
            recorder.feed(update(base::Update::UpdateNewChannelMessage(Box::new(new)))).await;
        }
        assert_eq!(take(&log), ["as channel", "admin 1", "admin 2", "linked post"]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_ephemeral_message_written_as_a_channel_counts_for_no_user() {
        let (client, recorder) = Client::recording();
        client.plugin(FloodLimit::per_user(1)).unwrap();
        let log = Log::default();
        let seen = log.clone();
        client.on_ephemeral_message(filters::all(), move |msg| {
            seen.lock().unwrap().push(msg.text.clone());
            async { Ok(()) }
        });
        let (group, channel) = (get_channel_id(5), get_channel_id(3));
        for (id, (from, text)) in (1..).zip([(channel, "c1"), (channel, "c2"), (1, "u1"), (1, "dropped")]) {
            let message = base::EphemeralMessage::EphemeralMessage(Box::new(types::EphemeralMessage {
                out: false,
                welcome_template: false,
                invert_media: false,
                noforwards: false,
                transcribed: false,
                id,
                from_id: get_peer(from),
                peer_id: Some(get_peer(group)),
                receiver_id: 1000,
                top_msg_id: None,
                date: 1,
                message: text.to_owned(),
                transcription_timestamps: None,
                entities: None,
                media: None,
                reply_markup: None,
                reply_to: None,
                rich_message: None,
                chat_instance: None,
                anchor_msg_id: None,
            }));
            let new = types::UpdateNewEphemeralMessage { message };
            recorder.feed(update(base::Update::UpdateNewEphemeralMessage(Box::new(new)))).await;
        }
        assert_eq!(take(&log), ["c1", "c2", "u1"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_business_accounts_owner_is_not_limited_in_its_chats() {
        let (client, recorder) = Client::recording();
        client.plugin(FloodLimit::per_chat(1)).unwrap();
        let log = Log::default();
        let seen = log.clone();
        client.on_business_message(filters::all(), move |msg| {
            seen.lock().unwrap().push(msg.text().to_owned());
            async { Ok(()) }
        });
        let sent = [(1, "customer"), (50, "owner"), (50, "owner"), (1, "dropped")];
        for (id, (from, text)) in (1..).zip(sent) {
            let message = message(id, Some(from), None, text);
            let new = types::UpdateBotNewBusinessMessage::new("connection".to_owned(), message, 0);
            recorder.feed(update(base::Update::UpdateBotNewBusinessMessage(Box::new(new)))).await;
        }
        assert_eq!(take(&log), ["customer", "owner", "owner"]);
    }
}
