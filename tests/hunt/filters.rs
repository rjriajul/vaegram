//! Filter edge cases, driven through `vaegram::test`: a filter is judged by whether its handler ran.
//!
//! A `TestMessage` is always plain text, so media, forwards and service messages are fed as raw updates
//! (`unstable-raw`), which is what the client's own tests do.

use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use vaegram::Client;
use vaegram::filters::{self, Filter};
use vaegram::test::{CallRecorder, TestCallbackQuery, TestChat, TestMessage, TestUpdate, TestUser};
use vaegram::types::{CallbackQuery, Message};
use vaegram::utils::get_channel_id;

const SECOND: Duration = Duration::from_secs(1);

/// Runs `f` and fails if it takes 5 seconds: a test client answers at once.
async fn soon<T>(f: impl Future<Output = T>) -> T {
    tokio::time::timeout(5 * SECOND, f).await.expect("it hung")
}

type Log = Arc<Mutex<Vec<&'static str>>>;

/// Feeds `update` and returns the labels of the handlers that ran, sorted so two handlers of one update can't race
/// the assertion.
async fn ran(recorder: &CallRecorder, log: &Log, update: impl Into<TestUpdate>) -> Vec<&'static str> {
    log.lock().unwrap().clear();
    soon(recorder.feed(update)).await;
    let mut seen = log.lock().unwrap().clone();
    seen.sort_unstable();
    seen
}

/// A fresh group per handler: within one group only the first matching handler runs (docs on
/// `src/handlers/mod.rs` `HandlerRef::group`), so a test that expects every matching filter to fire must spread
/// its handlers over groups. Every group gets its own turn.
fn next_group() -> i32 {
    static NEXT: AtomicI32 = AtomicI32::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Registers a message handler that appends `label` when it runs.
fn watch(client: &Client, log: &Log, label: &'static str, filter: Filter) {
    let log = log.clone();
    client
        .on_message(filter, move |_| {
            let log = log.clone();
            async move {
                log.lock().unwrap().push(label);
                Ok(())
            }
        })
        .group(next_group());
}

/// Registers an edited-message handler that appends `label` when it runs.
fn watch_edit(client: &Client, log: &Log, label: &'static str, filter: Filter) {
    let log = log.clone();
    client
        .on_edited_message(filter, move |_| {
            let log = log.clone();
            async move {
                log.lock().unwrap().push(label);
                Ok(())
            }
        })
        .group(next_group());
}

/// Registers a callback-query handler that appends `label` when it runs.
fn watch_query(client: &Client, log: &Log, label: &'static str, filter: Filter<CallbackQuery>) {
    let log = log.clone();
    client
        .on_callback_query(filter, move |_| {
            let log = log.clone();
            async move {
                log.lock().unwrap().push(label);
                Ok(())
            }
        })
        .group(next_group());
}

#[tokio::test]
async fn and_or_not_follow_boolean_logic() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    watch(&client, &log, "text+reply", filters::text() & filters::reply());
    watch(&client, &log, "text|reply", filters::text() | filters::reply());
    watch(&client, &log, "neither", !(filters::text() | filters::reply()));

    // Text and a reply header.
    let both = TestMessage::private(42, "hi").reply_to(7);
    assert_eq!(ran(&recorder, &log, both).await, ["text+reply", "text|reply"]);
    // Text alone, with no reply header.
    assert_eq!(ran(&recorder, &log, TestMessage::private(42, "hi")).await, ["text|reply"]);
    // A reply whose text is empty: no text, but a reply all the same.
    assert_eq!(ran(&recorder, &log, TestMessage::private(42, "").reply_to(7)).await, ["text|reply"]);
    // Neither: only the negated filter takes it.
    assert_eq!(ran(&recorder, &log, TestMessage::private(42, "")).await, ["neither"]);
}

#[tokio::test]
async fn a_closure_runs_only_when_the_cheap_filters_leave_it_undecided() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = |calls: &Arc<AtomicUsize>| {
        let calls = calls.clone();
        filters::create(move |_: &Message| {
            calls.fetch_add(1, Ordering::SeqCst);
            true
        })
    };
    watch(&client, &log, "text-then-closure", filters::text() & counted(&calls));
    watch(&client, &log, "closure-then-text", counted(&calls) & filters::text());

    // No text: the facts decide against both before either closure is asked, whatever the order.
    assert!(ran(&recorder, &log, TestMessage::private(42, "")).await.is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Text: both handlers run, each closure once.
    assert_eq!(ran(&recorder, &log, TestMessage::private(42, "hi")).await, ["closure-then-text", "text-then-closure"]);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn or_does_not_run_its_closure_once_a_cheaper_branch_matches() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    let calls = Arc::new(AtomicUsize::new(0));
    let never = {
        let calls = calls.clone();
        filters::create(move |_: &Message| {
            calls.fetch_add(1, Ordering::SeqCst);
            false
        })
    };
    watch(&client, &log, "reply-or-closure", filters::reply() | never);

    // The reply branch decides at once, so the closure is never asked.
    assert_eq!(ran(&recorder, &log, TestMessage::private(42, "hi").reply_to(7)).await, ["reply-or-closure"]);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // No reply: the closure decides, and says no.
    assert!(ran(&recorder, &log, TestMessage::private(42, "hi")).await.is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn group_covers_basic_groups_and_supergroups_but_not_channels() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    watch(&client, &log, "group", filters::group());
    watch(&client, &log, "supergroup", filters::supergroup());
    watch(&client, &log, "channel", filters::channel());
    watch(&client, &log, "private", filters::private());

    let user = TestUser::new(42);
    let group = TestMessage::in_chat(TestChat::group(5), user.clone(), "hi");
    assert_eq!(ran(&recorder, &log, group).await, ["group"]);
    let supergroup = TestMessage::in_chat(TestChat::supergroup(8), user.clone(), "hi");
    assert_eq!(ran(&recorder, &log, supergroup).await, ["group", "supergroup"]);
    let channel = TestMessage::in_chat(TestChat::channel(9), user.clone(), "post");
    assert_eq!(ran(&recorder, &log, channel).await, ["channel"]);
    assert_eq!(ran(&recorder, &log, TestMessage::private(42, "hi")).await, ["private"]);
}

#[tokio::test]
async fn private_takes_bots_and_direct_leaves_them_out() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    watch(&client, &log, "private", filters::private());
    watch(&client, &log, "direct", filters::direct());

    // A person in a private chat is both.
    let human = TestMessage::in_chat(TestChat::private(42), TestUser::new(42), "hi");
    assert_eq!(ran(&recorder, &log, human).await, ["direct", "private"]);
    // A private chat with a bot is `private` but not `direct`.
    let bot = TestMessage::in_chat(TestChat::private(43), TestUser::new(43).bot(true), "hi");
    assert_eq!(ran(&recorder, &log, bot).await, ["private"]);
}

#[tokio::test]
async fn a_forum_supergroup_is_a_group_with_topics() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    watch(&client, &log, "forum", filters::forum());
    watch(&client, &log, "group", filters::group());
    watch(&client, &log, "supergroup", filters::supergroup());
    watch(&client, &log, "channel", filters::channel());

    let forum = TestChat::supergroup(8).forum(true);
    let in_topic = TestMessage::in_chat(forum, TestUser::new(42), "hi").thread_id(3);
    assert_eq!(ran(&recorder, &log, in_topic).await, ["forum", "group", "supergroup"]);
}

#[tokio::test]
async fn chat_matches_bot_api_ids_only() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    watch(&client, &log, "basic group -5", filters::chat(-5));
    watch(&client, &log, "basic group 5", filters::chat(5));
    watch(&client, &log, "supergroup -100", filters::chat(get_channel_id(8)));
    watch(&client, &log, "supergroup 8", filters::chat(8));
    watch(&client, &log, "private 42", filters::chat(42));

    let user = TestUser::new(42);
    let group = TestMessage::in_chat(TestChat::group(5), user.clone(), "hi");
    assert_eq!(ran(&recorder, &log, group).await, ["basic group -5"]);
    let supergroup = TestMessage::in_chat(TestChat::supergroup(8), user, "hi");
    assert_eq!(ran(&recorder, &log, supergroup).await, ["supergroup -100"]);
    assert_eq!(ran(&recorder, &log, TestMessage::private(42, "hi")).await, ["private 42"]);
}

#[tokio::test]
async fn user_matches_a_person_or_a_chat_speaking_as_itself() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    watch(&client, &log, "user 42", filters::user(42));
    watch(&client, &log, "channel sender", filters::user(get_channel_id(9)));
    watch(&client, &log, "sender_chat", filters::sender_chat());

    let user = TestUser::new(42);
    let from_person = TestMessage::in_chat(TestChat::group(7), user.clone(), "hi");
    assert_eq!(ran(&recorder, &log, from_person).await, ["user 42"]);
    // A channel post comes from the channel itself, under its Bot-API id.
    let post = TestMessage::in_chat(TestChat::channel(9), user, "post");
    assert_eq!(ran(&recorder, &log, post).await, ["channel sender", "sender_chat"]);
}

#[tokio::test]
async fn outgoing_incoming_and_me_split_on_the_sender() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    watch(&client, &log, "incoming", filters::incoming());
    watch(&client, &log, "outgoing", filters::outgoing());
    watch(&client, &log, "me", filters::me());

    let user = TestUser::new(42);
    let from_user = TestMessage::in_chat(TestChat::group(7), user.clone(), "hi");
    assert_eq!(ran(&recorder, &log, from_user).await, ["incoming"]);
    // The same message from another device of this account.
    let own = TestMessage::in_chat(TestChat::group(7), user, "hi").outgoing(true);
    assert_eq!(ran(&recorder, &log, own).await, ["me", "outgoing"]);
}

#[tokio::test]
async fn reply_and_topic_come_from_the_reply_header() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    watch(&client, &log, "reply", filters::reply());
    watch(&client, &log, "topic 3", filters::topic(3));
    watch(&client, &log, "topic 4", filters::topic(4));

    let chat = TestChat::supergroup(8).forum(true);
    let user = TestUser::new(42);
    // A header that only names the topic root posts in the topic; it isn't a reply.
    let in_topic = TestMessage::in_chat(chat.clone(), user.clone(), "hi").thread_id(3);
    assert_eq!(ran(&recorder, &log, in_topic).await, ["topic 3"]);
    // A reply inside the topic is both.
    let reply_in_topic = TestMessage::in_chat(chat, user, "hi").thread_id(3).reply_to(5);
    assert_eq!(ran(&recorder, &log, reply_in_topic).await, ["reply", "topic 3"]);
    // A plain reply is a reply only.
    assert_eq!(ran(&recorder, &log, TestMessage::private(42, "hi").reply_to(5)).await, ["reply"]);
}

#[tokio::test]
async fn callback_data_matches_exactly_or_by_prefix() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    watch_query(&client, &log, "buy", filters::data("buy"));
    watch_query(&client, &log, "buy:1", filters::data("buy:1"));
    watch_query(&client, &log, "prefix buy:", filters::data_prefix("buy:"));
    let press = |data: &str| TestCallbackQuery::new(42, 42, 1, data);

    assert_eq!(ran(&recorder, &log, press("buy")).await, ["buy"]);
    // A prefix needs its own bytes: "buy" isn't "buy:".
    assert_eq!(ran(&recorder, &log, press("buy:1")).await, ["buy:1", "prefix buy:"]);
    assert!(ran(&recorder, &log, press("sell:1")).await.is_empty());
}

#[tokio::test]
async fn a_callback_reads_its_chat_and_the_one_who_pressed() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    watch_query(&client, &log, "channel", filters::channel());
    watch_query(&client, &log, "private", filters::private());
    watch_query(&client, &log, "presser", filters::user(42));
    watch_query(&client, &log, "chat channel", filters::chat(get_channel_id(9)));

    let in_channel = TestCallbackQuery::new(42, get_channel_id(9), 1, "x").chat(TestChat::channel(9));
    assert_eq!(ran(&recorder, &log, in_channel).await, ["channel", "chat channel", "presser"]);
    let in_private = TestCallbackQuery::new(42, 42, 1, "x");
    assert_eq!(ran(&recorder, &log, in_private).await, ["presser", "private"]);
}

#[tokio::test]
async fn filters_apply_to_edited_messages() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    watch_edit(&client, &log, "private text", filters::text() & filters::private());
    watch_edit(&client, &log, "text", filters::text());

    let edit = TestUpdate::EditedMessage(TestMessage::private(42, "fixed").id(3));
    assert_eq!(ran(&recorder, &log, edit).await, ["private text", "text"]);
    // An edit whose new text is empty has no text, so no text handler runs.
    let emptied = TestUpdate::EditedMessage(TestMessage::private(42, "").id(4));
    assert!(ran(&recorder, &log, emptied).await.is_empty());
}

#[tokio::test]
async fn channel_posts_and_their_edits_are_channel_messages() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    watch(&client, &log, "channel message", filters::channel() & filters::text());
    watch(&client, &log, "group message", filters::group());

    let post = |text: &str| TestMessage::in_chat(TestChat::channel(9), TestUser::new(42), text);
    assert_eq!(ran(&recorder, &log, post("post")).await, ["channel message"]);
    let group = TestMessage::in_chat(TestChat::supergroup(8), TestUser::new(42), "hi");
    assert_eq!(ran(&recorder, &log, group).await, ["group message"]);

    // An edit of a channel post is routed to the edited handlers, filtered the same way.
    watch_edit(&client, &log, "channel edit", filters::channel() & filters::text());
    let edit = TestUpdate::EditedMessage(post("fixed").id(4));
    assert_eq!(ran(&recorder, &log, edit).await, ["channel edit"]);
}

#[cfg(feature = "regex")]
#[tokio::test]
async fn regex_searches_text_in_any_script_and_across_lines() {
    use regex::Regex;

    let re = |pattern: &str| Regex::new(pattern).unwrap();
    let (client, recorder) = Client::recording();
    let log = Log::default();
    watch(&client, &log, "cyrillic", filters::regex(re("(?i)привет")));
    watch(&client, &log, "multiline", filters::regex(re("(?m)^world$")));
    watch(&client, &log, "empty pattern", filters::regex(re("")));

    assert_eq!(ran(&recorder, &log, TestMessage::private(42, "Привет, мир")).await, ["cyrillic", "empty pattern"]);
    assert_eq!(ran(&recorder, &log, TestMessage::private(42, "hello\nworld")).await, ["empty pattern", "multiline"]);
    // Nothing to search is never a match, even for a pattern that matches the empty string.
    assert!(ran(&recorder, &log, TestMessage::private(42, "")).await.is_empty());
}

// Raw updates: media, forwards and service messages, which a `TestMessage` can't carry.

#[cfg(feature = "unstable-raw")]
mod fixtures {
    use vaegram::raw::{base, types};
    use vaegram::utils::get_peer;

    /// Unix time on every message built here.
    pub(super) const DATE: i32 = 1_700_000_000;

    /// A message as Telegram sends it, with the fields the filters read set by the caller.
    pub(super) fn message(id: i32, chat_id: i64, from: Option<i64>, post: bool, text: &str) -> types::Message {
        types::Message {
            out: false,
            mentioned: false,
            media_unread: false,
            silent: false,
            post,
            from_scheduled: false,
            legacy: false,
            edit_hide: false,
            pinned: false,
            noforwards: false,
            invert_media: false,
            offline: false,
            video_processing_pending: false,
            paid_suggested_post_stars: false,
            paid_suggested_post_ton: false,
            transcribed: false,
            id,
            from_id: from.map(get_peer),
            from_boosts_applied: None,
            from_rank: None,
            peer_id: get_peer(chat_id),
            saved_peer_id: None,
            fwd_from: None,
            via_bot_id: None,
            via_business_bot_id: None,
            guestchat_via_from: None,
            reply_to: None,
            date: DATE,
            message: text.into(),
            transcription_timestamps: None,
            media: None,
            reply_markup: None,
            entities: None,
            views: None,
            forwards: None,
            replies: None,
            edit_date: None,
            post_author: None,
            grouped_id: None,
            reactions: None,
            restriction_reason: None,
            ttl_period: None,
            quick_reply_shortcut_id: None,
            effect: None,
            factcheck: None,
            report_delivery_until_date: None,
            paid_message_stars: None,
            suggested_post: None,
            schedule_repeat_period: None,
            summary_from_language: None,
            rich_message: None,
        }
    }

    /// The updates carrier for one update, with the users and chats Telegram would send along.
    pub(super) fn carrier(update: base::Update, users: Vec<base::User>, chats: Vec<base::Chat>) -> base::Updates {
        base::Updates::Updates(Box::new(types::Updates { updates: vec![update], users, chats, date: DATE, seq: 0 }))
    }

    /// A new message in a chat that isn't a channel.
    pub(super) fn new_message(m: types::Message) -> base::Updates {
        let update = types::UpdateNewMessage { message: base::Message::Message(Box::new(m)), pts: 1, pts_count: 1 };
        carrier(base::Update::UpdateNewMessage(Box::new(update)), Vec::new(), Vec::new())
    }

    /// A new message in a channel or supergroup.
    pub(super) fn new_channel_message(m: types::Message) -> base::Updates {
        let message = base::Message::Message(Box::new(m));
        let update = types::UpdateNewChannelMessage { message, pts: 1, pts_count: 1 };
        carrier(base::Update::UpdateNewChannelMessage(Box::new(update)), Vec::new(), Vec::new())
    }
}

#[cfg(feature = "unstable-raw")]
#[tokio::test]
async fn a_caption_is_caption_text_and_not_text() {
    use crate::filters::fixtures::{message, new_message};
    use vaegram::raw::{base, types};

    let (client, recorder) = Client::recording();
    let log = Log::default();
    watch(&client, &log, "caption", filters::caption());
    watch(&client, &log, "text", filters::text());
    watch(&client, &log, "media", filters::media());
    watch(&client, &log, "dice", filters::dice());
    watch(&client, &log, "command", filters::command("start"));

    let dice = |text: &str| {
        let mut m = message(1, 42, Some(42), false, text);
        m.media = Some(base::MessageMedia::MessageMediaDice(Box::new(types::MessageMediaDice {
            value: 6,
            emoticon: "🎲".into(),
            game_outcome: None,
        })));
        m
    };

    // A dice with a caption: media with a caption, and a command reads that caption.
    let captioned = TestUpdate::Raw(new_message(dice("/start now")));
    assert_eq!(ran(&recorder, &log, captioned).await, ["caption", "command", "dice", "media"]);
    // The same dice without one has neither text nor a caption.
    let bare = TestUpdate::Raw(new_message(dice("")));
    assert_eq!(ran(&recorder, &log, bare).await, ["dice", "media"]);
}

#[cfg(all(feature = "unstable-raw", feature = "regex"))]
#[tokio::test]
async fn regex_searches_a_caption_as_the_message_text() {
    use crate::filters::fixtures::{message, new_message};
    use regex::Regex;
    use vaegram::raw::{base, types};

    let (client, recorder) = Client::recording();
    let log = Log::default();
    watch(&client, &log, "regex", filters::regex(Regex::new(r"^order \d+$").unwrap()));
    watch(&client, &log, "text", filters::text());

    let dice = |text: &str| {
        let mut m = message(1, 42, Some(42), false, text);
        m.media = Some(base::MessageMedia::MessageMediaDice(Box::new(types::MessageMediaDice {
            value: 6,
            emoticon: "🎲".into(),
            game_outcome: None,
        })));
        m
    };

    // A caption is the text a regex searches, as `Message::caption` says it is.
    assert_eq!(ran(&recorder, &log, TestUpdate::Raw(new_message(dice("order 7")))).await, ["regex"]);
    // No match in the caption, and no text to match either.
    assert!(ran(&recorder, &log, TestUpdate::Raw(new_message(dice("nothing here")))).await.is_empty());
}

#[cfg(feature = "unstable-raw")]
#[tokio::test]
async fn a_photo_whose_file_is_gone_still_carries_its_caption() {
    use crate::filters::fixtures::{message, new_message};
    use vaegram::raw::{base, types};

    let (client, recorder) = Client::recording();
    let log = Log::default();
    watch(&client, &log, "caption", filters::caption());
    watch(&client, &log, "text", filters::text());
    watch(&client, &log, "photo", filters::photo());

    // A photo Telegram stripped: the message still has a photo media, but no readable file.
    let mut m = message(1, 42, Some(42), false, "hi");
    m.media = Some(base::MessageMedia::MessageMediaPhoto(Box::new(types::MessageMediaPhoto {
        spoiler: false,
        live_photo: false,
        photo: Some(base::Photo::PhotoEmpty(types::PhotoEmpty { id: 1 })),
        ttl_seconds: None,
        video: None,
    })));
    let update = TestUpdate::Raw(new_message(m));

    // What a handler on it reads: the sender's text is its caption, and its text is empty.
    type Seen = Option<(String, Option<String>, bool)>;
    let seen: Arc<Mutex<Seen>> = Arc::default();
    let sink = seen.clone();
    client
        .on_message(filters::all(), move |m: Message| {
            let sink = sink.clone();
            async move {
                *sink.lock().unwrap() =
                    Some((m.text().to_owned(), m.caption().map(str::to_owned), m.photo().is_none()));
                Ok(())
            }
        })
        .group(next_group());

    let seen_handlers = ran(&recorder, &log, update).await;
    assert_eq!(
        *seen.lock().unwrap(),
        Some((String::new(), Some("hi".to_owned()), true)),
        "the message itself calls this text a caption"
    );
    assert_eq!(seen_handlers, ["caption"]);
}

#[cfg(feature = "unstable-raw")]
#[tokio::test]
async fn forwarded_matches_a_message_with_a_forward_header() {
    use crate::filters::fixtures::{message, new_message};
    use vaegram::raw::{base, types};
    use vaegram::utils::get_peer;

    let (client, recorder) = Client::recording();
    let log = Log::default();
    watch(&client, &log, "forwarded", filters::forwarded());

    let mut forwarded = message(1, 42, Some(42), false, "look");
    forwarded.fwd_from = Some(base::MessageFwdHeader::MessageFwdHeader(Box::new(types::MessageFwdHeader {
        imported: false,
        saved_out: false,
        from_id: Some(get_peer(7)),
        from_name: None,
        date: 1,
        channel_post: None,
        post_author: None,
        saved_from_peer: None,
        saved_from_msg_id: None,
        saved_from_id: None,
        saved_from_name: None,
        saved_date: None,
        psa_type: None,
    })));
    assert_eq!(ran(&recorder, &log, TestUpdate::Raw(new_message(forwarded))).await, ["forwarded"]);
    // The same message without a header is not a forward.
    let plain = message(2, 42, Some(42), false, "look");
    assert!(ran(&recorder, &log, TestUpdate::Raw(new_message(plain))).await.is_empty());
}

#[cfg(feature = "unstable-raw")]
#[tokio::test]
async fn an_automatic_forward_from_a_linked_channel_is_linked() {
    use crate::filters::fixtures::{message, new_channel_message};
    use vaegram::raw::{base, types};
    use vaegram::utils::get_peer;

    let (client, recorder) = Client::recording();
    let log = Log::default();
    watch(&client, &log, "linked", filters::linked_channel());
    watch(&client, &log, "forwarded", filters::forwarded());
    watch(&client, &log, "group", filters::group());
    watch(&client, &log, "channel", filters::channel());
    watch(&client, &log, "channel sender", filters::user(get_channel_id(3)));

    // Channel 3's post 77, landed in the discussion group 5 with the channel as its sender.
    let origin = get_channel_id(3);
    let mut m = message(1, get_channel_id(5), Some(origin), false, "post text");
    m.fwd_from = Some(base::MessageFwdHeader::MessageFwdHeader(Box::new(types::MessageFwdHeader {
        imported: false,
        saved_out: false,
        from_id: Some(get_peer(origin)),
        from_name: None,
        date: 1,
        channel_post: Some(77),
        post_author: None,
        saved_from_peer: Some(get_peer(origin)),
        saved_from_msg_id: Some(77),
        saved_from_id: None,
        saved_from_name: None,
        saved_date: None,
        psa_type: None,
    })));
    let update = TestUpdate::Raw(new_channel_message(m));

    let automatic: Arc<Mutex<Option<bool>>> = Arc::default();
    let sink = automatic.clone();
    client
        .on_message(filters::all(), move |m: Message| {
            let sink = sink.clone();
            async move {
                *sink.lock().unwrap() = Some(m.is_automatic_forward);
                Ok(())
            }
        })
        .group(next_group());

    let seen_handlers = ran(&recorder, &log, update).await;
    assert_eq!(*automatic.lock().unwrap(), Some(true), "the message itself calls this an automatic forward");
    assert_eq!(seen_handlers, ["channel sender", "forwarded", "group", "linked"]);
}

#[cfg(feature = "unstable-raw")]
#[tokio::test]
async fn service_messages_match_their_chat_kind() {
    use crate::filters::fixtures::{DATE, carrier};
    use vaegram::raw::{base, types};
    use vaegram::utils::get_peer;

    let (client, recorder) = Client::recording();
    let log = Log::default();
    watch(&client, &log, "group", filters::group());
    watch(&client, &log, "channel", filters::channel());
    watch(&client, &log, "private", filters::private());
    watch(&client, &log, "photo removed", filters::delete_chat_photo());
    watch(&client, &log, "service", filters::service());

    // A photo-removal notice, the simplest service action that parses.
    let notice = |chat_id: i64, post: bool, id: i32| {
        base::Message::MessageService(Box::new(types::MessageService {
            out: false,
            mentioned: false,
            media_unread: false,
            reactions_are_possible: false,
            silent: false,
            post,
            legacy: false,
            id,
            from_id: Some(get_peer(42)),
            peer_id: get_peer(chat_id),
            saved_peer_id: None,
            reply_to: None,
            date: DATE,
            action: base::MessageAction::MessageActionChatDeletePhoto,
            reactions: None,
            ttl_period: None,
        }))
    };
    let channel_update = |message: base::Message| {
        let update = types::UpdateNewChannelMessage { message, pts: 1, pts_count: 1 };
        TestUpdate::Raw(carrier(base::Update::UpdateNewChannelMessage(Box::new(update)), Vec::new(), Vec::new()))
    };
    let group_update = |message: base::Message| {
        let update = types::UpdateNewMessage { message, pts: 1, pts_count: 1 };
        TestUpdate::Raw(carrier(base::Update::UpdateNewMessage(Box::new(update)), Vec::new(), Vec::new()))
    };

    // In a supergroup: a group, and a service message of its own kind.
    let in_supergroup = channel_update(notice(get_channel_id(8), false, 1));
    assert_eq!(ran(&recorder, &log, in_supergroup).await, ["group", "photo removed", "service"]);
    // In a broadcast channel: a channel.
    let in_channel = channel_update(notice(get_channel_id(9), true, 2));
    assert_eq!(ran(&recorder, &log, in_channel).await, ["channel", "photo removed", "service"]);
    // In a basic group: a group, never a private chat.
    let in_group = group_update(notice(-5, false, 3));
    assert_eq!(ran(&recorder, &log, in_group).await, ["group", "photo removed", "service"]);
}

#[cfg(feature = "unstable-raw")]
#[tokio::test]
async fn callback_bytes_that_are_not_utf8_still_match_a_prefix() {
    use crate::filters::fixtures::carrier;
    use vaegram::raw::{base, types};
    use vaegram::utils::get_peer;

    let (client, recorder) = Client::recording();
    let log = Log::default();
    watch_query(&client, &log, "prefix", filters::data_prefix(b"buy"));
    watch_query(&client, &log, "exact", filters::data(b"buy\xff"));

    let press = |data: &[u8]| {
        let update = types::UpdateBotCallbackQuery {
            query_id: 1,
            user_id: 42,
            peer: get_peer(42),
            msg_id: 1,
            chat_instance: 7,
            data: Some(data.to_vec()),
            game_short_name: None,
        };
        TestUpdate::Raw(carrier(base::Update::UpdateBotCallbackQuery(Box::new(update)), Vec::new(), Vec::new()))
    };

    assert_eq!(ran(&recorder, &log, press(b"buy\xff")).await, ["exact", "prefix"]);
    assert!(ran(&recorder, &log, press(b"sell\xff")).await.is_empty());
}

#[cfg(all(feature = "unstable-raw", feature = "regex"))]
#[tokio::test]
async fn regex_on_callback_data_that_is_not_utf8_agrees_with_matches() {
    use crate::filters::fixtures::carrier;
    use regex::Regex;
    use vaegram::filters::matches;
    use vaegram::raw::{base, types};
    use vaegram::utils::get_peer;

    let (client, recorder) = Client::recording();
    let log = Log::default();
    let re = Regex::new("^buy").unwrap();
    watch_query(&client, &log, "regex", filters::regex(re.clone()));

    // The query the handler would see, kept for `matches`.
    let seen: Arc<Mutex<Option<CallbackQuery>>> = Arc::default();
    let sink = seen.clone();
    client
        .on_callback_query(filters::all(), move |query| {
            let sink = sink.clone();
            async move {
                *sink.lock().unwrap() = Some(query);
                Ok(())
            }
        })
        .group(next_group());

    let update = types::UpdateBotCallbackQuery {
        query_id: 1,
        user_id: 42,
        peer: get_peer(42),
        msg_id: 1,
        chat_instance: 7,
        data: Some(b"buy:1\xff".to_vec()),
        game_short_name: None,
    };
    let press =
        TestUpdate::Raw(carrier(base::Update::UpdateBotCallbackQuery(Box::new(update)), Vec::new(), Vec::new()));

    let seen_handlers = ran(&recorder, &log, press).await;
    let query = seen.lock().unwrap().clone().expect("the query reached a handler");
    assert!(!matches(&re, &query).is_empty(), "the data the handler reads matches the same pattern");
    assert_eq!(seen_handlers, ["regex"]);
}
