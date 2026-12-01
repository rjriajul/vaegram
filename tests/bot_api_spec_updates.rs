//! One update of each Bot API kind through `getUpdates`, and the friendly fields the handler sees, checked
//! against the JSON the stub sent.
#![cfg(feature = "bot-api")]

mod bot_api_stub;

use std::collections::BTreeMap;
use std::time::Duration;

use bot_api_stub::{BOT, Stub, fixture, run, stopped};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use vaegram::enums::{ChatMemberStatus, ChatType, MessageEntityType, SubscriptionState};
use vaegram::types::{
    BotSubscriptionUpdated, CallbackOrigin, ChatBoostRemoved, ChatBoostSource, ChatBoostUpdated,
    DeletedBusinessMessages, GuestMessage, ManagedBotUpdated, Message, MessageGenerationStopped, MessageOrigin,
    PreCheckoutQuery, PurchasedPaidMedia, ReactionType, ServiceAction, ShippingQuery,
};
use vaegram::{Client, Error, filters};

/// The `date` of every message below.
const DATE: i32 = 1_790_000_000;
/// A supergroup or channel id, Bot API style.
const CHANNEL: i64 = -1_001_234_567_890;

fn user(id: i64, name: &str) -> Value {
    json!({ "id": id, "is_bot": false, "first_name": name })
}

fn bot(id: i64) -> Value {
    json!({ "id": id, "is_bot": true, "first_name": "Bot" })
}

fn private(id: i64) -> Value {
    json!({ "id": id, "type": "private", "first_name": "Ann" })
}

fn group(id: i64) -> Value {
    json!({ "id": id, "type": "group", "title": "Group" })
}

fn supergroup(id: i64) -> Value {
    json!({ "id": id, "type": "supergroup", "title": "Supergroup" })
}

fn sent(id: i64, chat: Value, from: Value, text: &str) -> Value {
    json!({ "message_id": id, "date": DATE, "chat": chat, "from": from, "text": text })
}

/// A message that reports an action rather than carrying text.
fn service(id: i64, chat: Value, from: Value) -> Value {
    json!({ "message_id": id, "date": DATE, "chat": chat, "from": from })
}

fn update(id: i64, kind: &str, value: Value) -> Value {
    let mut update = serde_json::Map::new();
    update.insert("update_id".into(), json!(id));
    update.insert(kind.into(), value);
    Value::Object(update)
}

/// Every new message a handler got, in arrival order.
fn messages(client: &Client) -> mpsc::UnboundedReceiver<Message> {
    let (tx, rx) = mpsc::unbounded_channel();
    client.on_message(filters::all(), move |m| {
        let tx = tx.clone();
        async move {
            let _ = tx.send(m);
            Ok::<_, Error>(())
        }
    });
    rx
}

/// Every edited message a handler got, in arrival order.
fn edited(client: &Client) -> mpsc::UnboundedReceiver<Message> {
    let (tx, rx) = mpsc::unbounded_channel();
    client.on_edited_message(filters::all(), move |m| {
        let tx = tx.clone();
        async move {
            let _ = tx.send(m);
            Ok::<_, Error>(())
        }
    });
    rx
}

/// The next value, panicking if no handler sent one in time.
async fn one<T>(seen: &mut mpsc::UnboundedReceiver<T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), seen.recv())
        .await
        .expect("no handler ran")
        .expect("the channel closed")
}

async fn end(client: &Client, handle: tokio::task::JoinHandle<vaegram::Result<()>>) {
    client.stop();
    stopped(handle).await.unwrap();
}

#[tokio::test]
async fn messages_keep_their_text_sender_and_bot_api_chat_ids() {
    let mut m = sent(41, private(7), user(7, "Ann"), "hello");
    m["from"]["username"] = json!("ann");
    let in_group = sent(43, group(-42), user(8, "Bo"), "in a group");
    let stub = Stub::start(vec![update(1, "message", m), update(2, "message", in_group)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let mut seen = messages(&client);
    let handle = run(&client);

    let mut got = BTreeMap::new();
    for _ in 0..2 {
        let m = one(&mut seen).await;
        got.insert(m.id, m);
    }
    let m = &got[&41];
    assert_eq!((m.id, m.date, m.outgoing), (41, DATE, false));
    assert_eq!((m.chat.id, m.chat.kind), (7, ChatType::Private));
    assert_eq!(m.from_user.as_ref().map(|u| u.id), Some(7));
    assert_eq!(m.from_user.as_ref().and_then(|u| u.username.clone()), Some("ann".to_owned()));
    assert_eq!(m.text(), "hello");
    let group_message = &got[&43];
    assert_eq!((group_message.chat.id, group_message.chat.kind), (-42, ChatType::Group));
    assert_eq!(group_message.from_user.as_ref().map(|u| u.id), Some(8));
    assert_eq!(group_message.text(), "in a group");
    end(&client, handle).await;
}

/// Bot API entity offsets are UTF-16 code units, so the emoji before the bold text counts as two.
#[tokio::test]
async fn entities_keep_their_utf16_offsets_and_kinds() {
    let mut m = sent(42, private(7), user(7, "Ann"), "👋 hi mark");
    m["entities"] = json!([
        { "type": "custom_emoji", "offset": 0, "length": 2, "custom_emoji_id": "555" },
        { "type": "bold", "offset": 3, "length": 2 },
        { "type": "text_mention", "offset": 6, "length": 4, "user": user(77, "Bo") },
    ]);
    let stub = Stub::start(vec![update(2, "message", m)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let mut seen = messages(&client);
    let handle = run(&client);

    let m = one(&mut seen).await;
    let entities = m.entities().expect("three entities");
    assert_eq!(entities.len(), 3);
    let emoji = (entities[0].kind, entities[0].offset, entities[0].length, entities[0].custom_emoji_id);
    assert_eq!(emoji, (MessageEntityType::CustomEmoji, 0, 2, Some(555)));
    assert_eq!((entities[1].kind, entities[1].offset, entities[1].length), (MessageEntityType::Bold, 3, 2));
    assert_eq!(entities[2].kind, MessageEntityType::TextMention);
    assert_eq!((entities[2].offset, entities[2].length), (6, 4));
    assert_eq!(entities[2].user.as_ref().map(|u| u.id), Some(77));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_reply_names_the_message_it_answers() {
    let mut m = sent(50, private(7), user(7, "Ann"), "answer");
    m["reply_to_message"] = sent(49, private(7), user(8, "Bo"), "original");
    let stub = Stub::start(vec![update(3, "message", m)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let mut seen = messages(&client);
    let handle = run(&client);

    let m = one(&mut seen).await;
    assert_eq!(m.reply_to_message_id, Some(49));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_quote_keeps_its_text_position_and_entities() {
    let mut m = sent(51, private(7), user(7, "Ann"), "answer");
    m["reply_to_message"] = sent(49, private(7), user(8, "Bo"), "the original");
    m["quote"] = json!({
        "text": "original",
        "position": 4,
        "is_manual": true,
        "entities": [{ "type": "bold", "offset": 0, "length": 4 }],
    });
    let stub = Stub::start(vec![update(4, "message", m)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let mut seen = messages(&client);
    let handle = run(&client);

    let m = one(&mut seen).await;
    let quote = m.quote.as_ref().expect("a quote");
    assert_eq!((quote.text.as_str(), quote.position, quote.is_manual), ("original", 4, true));
    let entities = quote.entities.as_ref().expect("a bold entity");
    assert_eq!((entities.len(), entities[0].kind), (1, MessageEntityType::Bold));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_forward_keeps_who_and_where_it_came_from() {
    let mut by_user = sent(60, private(7), user(7, "Ann"), "a user");
    by_user["forward_origin"] = json!({ "type": "user", "date": DATE, "sender_user": user(7, "Ann") });
    let mut hidden = sent(61, private(7), user(7, "Ann"), "a hidden user");
    hidden["forward_origin"] = json!({ "type": "hidden_user", "date": DATE, "sender_user_name": "Ghost" });
    let mut from_chat = sent(62, private(7), user(7, "Ann"), "a chat");
    from_chat["forward_origin"] =
        json!({ "type": "chat", "date": DATE, "sender_chat": group(-42), "author_signature": "Admin" });
    let mut from_channel = sent(63, private(7), user(7, "Ann"), "a channel");
    from_channel["forward_origin"] = json!({
        "type": "channel", "date": DATE,
        "chat": { "id": CHANNEL, "type": "channel", "title": "News" },
        "message_id": 88, "author_signature": "Editor",
    });
    let updates = vec![
        update(5, "message", by_user),
        update(6, "message", hidden),
        update(7, "message", from_chat),
        update(8, "message", from_channel),
    ];
    let stub = Stub::start(updates).await;
    let client = stub.client("bot_api_spec_updates").await;
    let mut seen = messages(&client);
    let handle = run(&client);

    let mut origins = BTreeMap::new();
    for _ in 0..4 {
        let m = one(&mut seen).await;
        origins.insert(m.id, m.forward_origin);
    }
    let origin = |id: i32| origins.get(&id).and_then(|o| o.as_deref()).expect("a forward origin");
    assert!(matches!(origin(60), MessageOrigin::User { sender_user, .. } if sender_user.id == 7));
    assert!(matches!(origin(61), MessageOrigin::HiddenUser { sender_user_name, .. } if sender_user_name == "Ghost"));
    assert!(matches!(
        origin(62),
        MessageOrigin::Chat { sender_chat, author_signature, .. }
            if sender_chat.id == -42 && author_signature.as_deref() == Some("Admin")
    ));
    assert!(matches!(
        origin(63),
        MessageOrigin::Channel { chat, message_id, author_signature, .. }
            if chat.id == CHANNEL && *message_id == 88 && author_signature.as_deref() == Some("Editor")
    ));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_forum_topic_message_carries_its_thread_id() {
    let mut m = sent(70, supergroup(CHANNEL), user(7, "Ann"), "in a topic");
    m["message_thread_id"] = json!(300);
    m["is_topic_message"] = json!(true);
    let stub = Stub::start(vec![update(9, "message", m)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let mut seen = messages(&client);
    let handle = run(&client);

    let m = one(&mut seen).await;
    assert_eq!((m.message_thread_id, m.is_topic_message), (Some(300), true));
    assert_eq!((m.reply_to_message_id, m.chat.id), (None, CHANNEL));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_reply_in_a_topic_keeps_both_the_reply_and_the_thread() {
    let mut m = sent(71, supergroup(CHANNEL), user(7, "Ann"), "answer");
    m["message_thread_id"] = json!(300);
    m["is_topic_message"] = json!(true);
    m["reply_to_message"] = sent(301, supergroup(CHANNEL), user(8, "Bo"), "question");
    let stub = Stub::start(vec![update(10, "message", m)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let mut seen = messages(&client);
    let handle = run(&client);

    let m = one(&mut seen).await;
    assert_eq!((m.reply_to_message_id, m.message_thread_id, m.is_topic_message), (Some(301), Some(300), true));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_reply_in_a_comment_thread_keeps_the_thread() {
    // A discussion group's comment thread is no forum topic: the Bot API sends the thread id without the flag.
    let mut m = sent(74, supergroup(CHANNEL), user(7, "Ann"), "agreed");
    m["message_thread_id"] = json!(400);
    m["reply_to_message"] = sent(401, supergroup(CHANNEL), user(8, "Bo"), "a comment");
    let stub = Stub::start(vec![update(13, "message", m)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let mut seen = messages(&client);
    let handle = run(&client);

    let m = one(&mut seen).await;
    assert_eq!((m.reply_to_message_id, m.message_thread_id, m.is_topic_message), (Some(401), Some(400), false));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_message_sent_through_a_bot_names_it() {
    let mut m = sent(72, private(7), user(7, "Ann"), "via");
    m["via_bot"] = json!({ "id": 55, "is_bot": true, "first_name": "Inline", "username": "inline_bot" });
    let stub = Stub::start(vec![update(11, "message", m)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let mut seen = messages(&client);
    let handle = run(&client);

    let m = one(&mut seen).await;
    assert_eq!(m.via_bot.as_ref().map(|b| (b.id, b.username.clone())), Some((55, Some("inline_bot".to_owned()))));
    end(&client, handle).await;
}

#[tokio::test]
async fn an_edited_message_arrives_as_an_edit_with_its_edit_date() {
    let mut m = sent(73, private(7), user(7, "Ann"), "edited");
    m["edit_date"] = json!(DATE + 100);
    let stub = Stub::start(vec![update(12, "edited_message", m)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let mut seen = edited(&client);
    let handle = run(&client);

    let m = one(&mut seen).await;
    assert_eq!((m.id, m.text(), m.edit_date), (73, "edited", Some(DATE + 100)));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_channel_post_keeps_its_channel_id_and_signature() {
    let mut m = sent(74, json!({ "id": CHANNEL, "type": "channel", "title": "News" }), bot(BOT), "news");
    m["author_signature"] = json!("Editor");
    let stub = Stub::start(vec![update(13, "channel_post", m)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let mut seen = messages(&client);
    let handle = run(&client);

    let m = one(&mut seen).await;
    assert_eq!((m.channel_post, m.chat.id, m.chat.kind), (true, CHANNEL, ChatType::Channel));
    assert_eq!(m.author_signature.as_deref(), Some("Editor"));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_message_sent_as_a_chat_names_the_sender_chat() {
    let m = json!({
        "message_id": 75,
        "date": DATE,
        "chat": group(-42),
        "sender_chat": { "id": CHANNEL, "type": "channel", "title": "News" },
        "author_signature": "Editor",
        "text": "an anonymous admin",
    });
    let stub = Stub::start(vec![update(14, "message", m)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let mut seen = messages(&client);
    let handle = run(&client);

    let m = one(&mut seen).await;
    assert_eq!((m.chat.id, m.from_user.is_none()), (-42, true));
    assert_eq!(m.sender_chat.as_ref().map(|c| c.id), Some(CHANNEL));
    assert_eq!(m.author_signature.as_deref(), Some("Editor"));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_callback_query_keeps_its_data_and_chat() {
    let stub = Stub::start(vec![fixture("update-callback-query.json")]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let (tx, mut seen) = mpsc::unbounded_channel();
    client.on_callback_query(filters::all(), move |q| {
        let tx = tx.clone();
        async move {
            let origin = match q.origin {
                CallbackOrigin::Message { chat, message_id, .. } => (chat.id, message_id),
                other => panic!("not a message query: {other:?}"),
            };
            let _ = tx.send((q.id, q.from_user.id, q.chat_instance, q.data, origin));
            Ok::<_, Error>(())
        }
    });
    let handle = run(&client);

    let query = one(&mut seen).await;
    assert_eq!(
        query,
        (
            4_382_901_234_567_890_123,
            111000006,
            -1_234_567_890_123_456_789,
            "order:1042:confirm".to_owned(),
            (111000006, 2001)
        )
    );
    end(&client, handle).await;
}

#[tokio::test]
async fn a_callback_on_an_inline_message_keeps_the_inline_message_id() {
    let inline = "AgAAABXNWwcAAAAAKgAAAE-XIcX_____";
    let query = json!({
        "id": "4382901234567890125",
        "from": user(7, "Ann"),
        "inline_message_id": inline,
        "chat_instance": "-42",
        "data": "tap",
    });
    let stub = Stub::start(vec![update(15, "callback_query", query)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let (tx, mut seen) = mpsc::unbounded_channel();
    client.on_callback_query(filters::all(), move |q| {
        let tx = tx.clone();
        async move {
            let origin = match q.origin {
                CallbackOrigin::Inline(id) => id.to_string(),
                other => panic!("not an inline query: {other:?}"),
            };
            let _ = tx.send((q.chat_instance, q.data, origin));
            Ok::<_, Error>(())
        }
    });
    let handle = run(&client);

    let query = one(&mut seen).await;
    assert_eq!(query, (-42, "tap".to_owned(), inline.to_owned()));
    end(&client, handle).await;
}

#[tokio::test]
async fn an_inline_query_keeps_its_text_offset_and_chat_type() {
    let query = json!({
        "id": "777",
        "from": user(7, "Ann"),
        "query": "cats",
        "offset": "next",
        "chat_type": "supergroup",
    });
    let stub = Stub::start(vec![update(16, "inline_query", query)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let (tx, mut seen) = mpsc::unbounded_channel();
    client.on_inline_query(filters::all(), move |q| {
        let tx = tx.clone();
        async move {
            let _ = tx.send((q.id, q.from_user.id, q.query, q.offset, q.chat_type));
            Ok::<_, Error>(())
        }
    });
    let handle = run(&client);

    let query = one(&mut seen).await;
    assert_eq!(query, (777, 7, "cats".to_owned(), "next".to_owned(), Some(ChatType::Supergroup)));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_chosen_inline_result_keeps_the_inline_message_id() {
    let inline = "AgAAABXNWwcAAAAAKgAAAE-XIcX_____";
    let result = json!({
        "result_id": "r-1",
        "from": user(7, "Ann"),
        "inline_message_id": inline,
        "query": "cats",
    });
    let stub = Stub::start(vec![update(17, "chosen_inline_result", result)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let (tx, mut seen) = mpsc::unbounded_channel();
    client.on_chosen_inline_result(filters::all(), move |r| {
        let tx = tx.clone();
        async move {
            let _ = tx.send((r.result_id, r.from_user.id, r.query, r.inline_message_id.map(|i| i.to_string())));
            Ok::<_, Error>(())
        }
    });
    let handle = run(&client);

    let result = one(&mut seen).await;
    assert_eq!(result, ("r-1".to_owned(), 7, "cats".to_owned(), Some(inline.to_owned())));
    end(&client, handle).await;
}

fn member(value: &str, id: i64) -> Value {
    json!({ "status": value, "user": user(id, "Member") })
}

fn administrator(id: i64) -> Value {
    json!({
        "status": "administrator",
        "user": user(id, "Member"),
        "can_be_edited": true,
        "is_anonymous": false,
        "can_manage_chat": false,
        "can_delete_messages": false,
        "can_manage_video_chats": false,
        "can_restrict_members": false,
        "can_promote_members": false,
        "can_change_info": false,
        "can_invite_users": false,
        "can_post_stories": false,
        "can_edit_stories": false,
        "can_delete_stories": false,
        "can_send_welcome_messages": false,
    })
}

#[tokio::test]
async fn a_chat_member_change_reaches_chat_member_updated() {
    let change = json!({
        "chat": group(-42),
        "from": user(8, "Admin"),
        "date": DATE,
        "old_chat_member": member("member", 7),
        "new_chat_member": administrator(7),
    });
    let joined = json!({
        "chat": supergroup(CHANNEL),
        "from": user(8, "Admin"),
        "date": DATE,
        "old_chat_member": member("left", 7),
        "new_chat_member": member("member", 7),
        "via_join_request": true,
    });
    let stub = Stub::start(vec![update(18, "chat_member", change), update(19, "chat_member", joined)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let (tx, mut seen) = mpsc::unbounded_channel();
    client.on_chat_member_updated(filters::all(), move |c| {
        let tx = tx.clone();
        async move {
            let statuses = (c.old_chat_member.map(|m| m.status), c.new_chat_member.map(|m| (m.status, m.user.id)));
            let _ = tx.send((c.chat.id, c.from_user.id, c.date, statuses, c.invite_link.is_some(), c.via_join_request));
            Ok::<_, Error>(())
        }
    });
    let handle = run(&client);

    let change = one(&mut seen).await;
    assert_eq!((change.0, change.1, change.2), (-42, 8, DATE));
    assert_eq!(change.3.0, Some(ChatMemberStatus::Member));
    assert_eq!(change.3.1, Some((ChatMemberStatus::Administrator, 7)));
    // No invite link and no join request: the member was added directly.
    assert_eq!((change.4, change.5), (false, false));

    let joined = one(&mut seen).await;
    assert_eq!((joined.0, joined.4, joined.5), (CHANNEL, false, true));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_private_chat_block_reaches_my_chat_member() {
    let change = json!({
        "chat": private(7),
        "from": user(7, "Ann"),
        "date": DATE,
        "old_chat_member": { "status": "member", "user": bot(BOT) },
        // `tools/botapi/spec.json`, ChatMemberBanned: `until_date` is required, as the raw type's `i64` has no
        // default; without it the whole update fails to parse and is dropped.
        "new_chat_member": { "status": "kicked", "user": bot(BOT), "until_date": 0 },
    });
    let stub = Stub::start(vec![update(20, "my_chat_member", change)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let (tx, mut seen) = mpsc::unbounded_channel();
    client.on_my_chat_member(filters::private(), move |c| {
        let tx = tx.clone();
        async move {
            let statuses = (c.old_chat_member.map(|m| m.status), c.new_chat_member.map(|m| (m.status, m.user.id)));
            let _ = tx.send((c.chat.id, c.chat.kind, c.from_user.id, statuses));
            Ok::<_, Error>(())
        }
    });
    let handle = run(&client);

    let change = one(&mut seen).await;
    assert_eq!((change.0, change.1, change.2), (7, ChatType::Private, 7));
    assert_eq!(change.3.0, Some(ChatMemberStatus::Member));
    assert_eq!(change.3.1, Some((ChatMemberStatus::Banned, BOT)));
    end(&client, handle).await;
}

#[tokio::test]
async fn the_bots_own_membership_change_reaches_my_chat_member() {
    let change = json!({
        "chat": supergroup(CHANNEL),
        "from": user(8, "Admin"),
        "date": DATE,
        "old_chat_member": { "status": "left", "user": bot(BOT) },
        "new_chat_member": { "status": "member", "user": bot(BOT) },
    });
    let stub = Stub::start(vec![update(19, "my_chat_member", change)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let (tx, mut seen) = mpsc::unbounded_channel();
    client.on_my_chat_member(filters::all(), move |c| {
        let tx = tx.clone();
        async move {
            let statuses = (c.old_chat_member.map(|m| m.status), c.new_chat_member.map(|m| (m.status, m.user.id)));
            let _ = tx.send((c.chat.id, c.from_user.id, statuses));
            Ok::<_, Error>(())
        }
    });
    let handle = run(&client);

    let change = one(&mut seen).await;
    assert_eq!((change.0, change.1), (CHANNEL, 8));
    assert_eq!(change.2.0, Some(ChatMemberStatus::Left));
    assert_eq!(change.2.1, Some((ChatMemberStatus::Member, BOT)));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_join_request_reaches_chat_join_request() {
    let request = json!({
        "chat": supergroup(CHANNEL),
        "from": user(7, "Ann"),
        "user_chat_id": 7,
        "date": DATE,
        "bio": "hello",
        "invite_link": {
            "invite_link": "https://t.me/+abc",
            "creator": user(8, "Admin"),
            "creates_join_request": true,
            "is_primary": false,
            "is_revoked": false,
        },
    });
    let stub = Stub::start(vec![update(20, "chat_join_request", request)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let (tx, mut seen) = mpsc::unbounded_channel();
    client.on_chat_join_request(filters::all(), move |r| {
        let tx = tx.clone();
        async move {
            let _ = tx.send((r.chat.id, r.from_user.id, r.date, r.bio, r.invite_link));
            Ok::<_, Error>(())
        }
    });
    let handle = run(&client);

    let request = one(&mut seen).await;
    assert_eq!(request, (CHANNEL, 7, DATE, Some("hello".to_owned()), Some("https://t.me/+abc".to_owned())));
    end(&client, handle).await;
}

#[tokio::test]
async fn reaction_updates_reach_both_reaction_handlers() {
    let reaction = json!({
        "chat": supergroup(CHANNEL),
        "message_id": 12,
        "user": user(7, "Ann"),
        "date": DATE,
        "old_reaction": [],
        "new_reaction": [{ "type": "emoji", "emoji": "👍" }],
    });
    let counts = json!({
        "chat": supergroup(CHANNEL),
        "message_id": 12,
        "date": DATE,
        "reactions": [{ "type": { "type": "emoji", "emoji": "👍" }, "total_count": 3 }],
    });
    let updates = vec![update(21, "message_reaction", reaction), update(22, "message_reaction_count", counts)];
    let stub = Stub::start(updates).await;
    let client = stub.client("bot_api_spec_updates").await;
    let (tx, mut seen) = mpsc::unbounded_channel();
    client.on_message_reaction(filters::all(), move |r| {
        let tx = tx.clone();
        async move {
            let _ = tx.send(r);
            Ok::<_, Error>(())
        }
    });
    let (count_tx, mut count_seen) = mpsc::unbounded_channel();
    client.on_message_reaction_count(filters::all(), move |c| {
        let count_tx = count_tx.clone();
        async move {
            let _ = count_tx.send(c);
            Ok::<_, Error>(())
        }
    });
    let handle = run(&client);

    let reaction = one(&mut seen).await;
    assert_eq!((reaction.chat.id, reaction.message_id, reaction.date), (CHANNEL, 12, DATE));
    assert_eq!(reaction.user.as_ref().map(|u| u.id), Some(7));
    assert!(reaction.old_reaction.is_empty());
    assert_eq!(reaction.new_reaction, vec![ReactionType::Emoji("👍".into())]);

    let counts = one(&mut count_seen).await;
    assert_eq!((counts.chat.id, counts.message_id, counts.date), (CHANNEL, 12, DATE));
    assert_eq!(counts.reactions.len(), 1);
    assert_eq!(counts.reactions[0].kind, ReactionType::Emoji("👍".into()));
    assert_eq!(counts.reactions[0].total_count, 3);
    end(&client, handle).await;
}

#[tokio::test]
async fn poll_updates_reach_on_poll_and_on_poll_answer() {
    let poll = json!({
        "id": "900",
        "question": "2 + 2?",
        "options": [
            { "persistent_id": "a", "text": "3", "voter_count": 1 },
            { "persistent_id": "b", "text": "4", "voter_count": 5 },
        ],
        "total_voter_count": 6,
        "is_closed": true,
        "is_anonymous": true,
        "type": "quiz",
        "allows_multiple_answers": false,
        "allows_revoting": true,
        "members_only": false,
        "correct_option_ids": [1],
    });
    let answer = json!({ "poll_id": "900", "user": user(7, "Ann"), "option_ids": [1], "option_persistent_ids": ["b"] });
    let updates = vec![update(23, "poll", poll), update(24, "poll_answer", answer)];
    let stub = Stub::start(updates).await;
    let client = stub.client("bot_api_spec_updates").await;
    let (tx, mut seen) = mpsc::unbounded_channel();
    client.on_poll(filters::all(), move |p| {
        let tx = tx.clone();
        async move {
            let _ = tx.send(p);
            Ok::<_, Error>(())
        }
    });
    let (answer_tx, mut answer_seen) = mpsc::unbounded_channel();
    client.on_poll_answer(filters::all(), move |a| {
        let answer_tx = answer_tx.clone();
        async move {
            let _ = answer_tx.send(a);
            Ok::<_, Error>(())
        }
    });
    let handle = run(&client);

    let poll = one(&mut seen).await;
    assert!(poll.chat.is_none(), "a poll update names no chat");
    assert_eq!((poll.poll.id, poll.poll.question.as_str()), (900, "2 + 2?"));
    assert_eq!((poll.poll.is_closed, poll.poll.total_voter_count), (true, 6));
    assert_eq!(poll.poll.options.iter().map(|o| o.text.as_str()).collect::<Vec<_>>(), ["3", "4"]);
    assert_eq!(poll.poll.options[1].voter_count, 5);
    assert_eq!(poll.poll.correct_option_ids, [1]);

    let answer = one(&mut answer_seen).await;
    assert_eq!((answer.poll_id, answer.user.as_ref().map(|u| u.id)), (900, Some(7)));
    assert_eq!(answer.option_ids, [1]);
    end(&client, handle).await;
}

#[tokio::test]
async fn new_members_arrive_as_a_service_message() {
    let mut m = service(80, group(-42), user(8, "Admin"));
    m["new_chat_members"] = json!([user(7, "Ann"), user(9, "Bo")]);
    let stub = Stub::start(vec![update(25, "message", m)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let mut seen = messages(&client);
    let handle = run(&client);

    let m = one(&mut seen).await;
    match m.service {
        Some(ServiceAction::NewChatMembers(users)) => {
            assert_eq!(users.iter().map(|u| u.id).collect::<Vec<_>>(), [7, 9]);
        }
        other => panic!("not a join service message: {other:?}"),
    }
    end(&client, handle).await;
}

#[tokio::test]
async fn service_messages_report_left_members_and_pins() {
    let mut left = service(81, group(-42), user(8, "Admin"));
    left["left_chat_member"] = user(7, "Ann");
    let mut pin = service(82, group(-42), user(8, "Admin"));
    pin["pinned_message"] = sent(44, group(-42), user(7, "Ann"), "pinned");
    let updates = vec![update(26, "message", left), update(27, "message", pin)];
    let stub = Stub::start(updates).await;
    let client = stub.client("bot_api_spec_updates").await;
    let mut seen = messages(&client);
    let handle = run(&client);

    let mut services = BTreeMap::new();
    for _ in 0..2 {
        let m = one(&mut seen).await;
        services.insert(m.id, m.service);
    }
    assert!(matches!(services.get(&81), Some(Some(ServiceAction::LeftChatMember(u))) if u.id == 7));
    assert!(matches!(services.get(&82), Some(Some(ServiceAction::PinnedMessage(44)))));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_group_upgrade_reports_both_chat_ids() {
    let mut to = service(83, group(-42), user(8, "Admin"));
    to["migrate_to_chat_id"] = json!(CHANNEL);
    let mut from = service(84, supergroup(CHANNEL), user(8, "Admin"));
    from["migrate_from_chat_id"] = json!(-42);
    let updates = vec![update(28, "message", to), update(29, "message", from)];
    let stub = Stub::start(updates).await;
    let client = stub.client("bot_api_spec_updates").await;
    let mut seen = messages(&client);
    let handle = run(&client);

    let mut services = BTreeMap::new();
    for _ in 0..2 {
        let m = one(&mut seen).await;
        services.insert(m.id, m.service);
    }
    assert!(matches!(services.get(&83), Some(Some(ServiceAction::MigrateToChatId(id))) if *id == CHANNEL));
    assert!(matches!(services.get(&84), Some(Some(ServiceAction::MigrateFromChatId(id))) if *id == -42));
    end(&client, handle).await;
}

#[tokio::test]
async fn successful_payment_and_title_changes_are_service_messages() {
    let mut paid = service(85, private(7), user(7, "Ann"));
    paid["successful_payment"] = json!({
        "currency": "XTR",
        "total_amount": 5,
        "invoice_payload": "p",
        "telegram_payment_charge_id": "t",
        "provider_payment_charge_id": "pr",
        "is_recurring": true,
        "is_first_recurring": true,
    });
    let mut renamed = service(86, group(-42), user(8, "Admin"));
    renamed["new_chat_title"] = json!("T");
    let updates = vec![update(31, "message", paid), update(32, "message", renamed)];
    let stub = Stub::start(updates).await;
    let client = stub.client("bot_api_spec_updates").await;

    let (paid_tx, mut paid_seen) = mpsc::unbounded_channel();
    client.on_message(filters::successful_payment(), move |m| {
        let paid_tx = paid_tx.clone();
        async move {
            let _ = paid_tx.send(m.service);
            Ok::<_, Error>(())
        }
    });
    let (title_tx, mut title_seen) = mpsc::unbounded_channel();
    client.on_message(filters::new_chat_title(), move |m| {
        let title_tx = title_tx.clone();
        async move {
            let _ = title_tx.send(m.service);
            Ok::<_, Error>(())
        }
    });
    let handle = run(&client);

    let Some(ServiceAction::SuccessfulPayment(p)) = one(&mut paid_seen).await else {
        panic!("a payment message did not reach the payment filter")
    };
    assert_eq!(
        (
            p.currency.as_str(),
            p.total_amount,
            p.invoice_payload.as_str(),
            p.telegram_payment_charge_id.as_str(),
            p.provider_payment_charge_id.as_str(),
        ),
        ("XTR", 5, "p", "t", "pr")
    );
    assert!(p.is_recurring && p.is_first_recurring);
    assert!(matches!(one(&mut title_seen).await, Some(ServiceAction::NewChatTitle(title)) if title == "T"));
    end(&client, handle).await;
}

#[tokio::test]
async fn other_service_messages_are_service_messages_too() {
    let mut topic = service(87, supergroup(CHANNEL), user(8, "Admin"));
    topic["forum_topic_created"] = json!({ "name": "News", "icon_color": 7_322_096 });
    let mut photo = service(88, group(-42), user(8, "Admin"));
    photo["delete_chat_photo"] = json!(true);
    let mut call = service(89, supergroup(CHANNEL), user(8, "Admin"));
    call["video_chat_ended"] = json!({ "duration": 60 });
    let mut shared = service(90, private(7), user(7, "Ann"));
    shared["users_shared"] = json!({ "request_id": 3, "users": [{ "user_id": 9, "first_name": "Bo" }] });
    let mut hidden = service(91, supergroup(CHANNEL), user(8, "Admin"));
    hidden["general_forum_topic_hidden"] = json!({});
    let updates = [topic, photo, call, shared, hidden].into_iter().zip(33..).map(|(m, id)| update(id, "message", m));
    let stub = Stub::start(updates.collect()).await;
    let client = stub.client("bot_api_spec_updates").await;
    let mut seen = messages(&client);
    let handle = run(&client);

    let mut got = BTreeMap::new();
    for _ in 0..5 {
        let m = one(&mut seen).await;
        assert_eq!(m.text(), "", "{m:?}");
        got.insert(m.id, m);
    }
    let service = |id: i32| got[&id].service.as_ref().unwrap_or_else(|| panic!("message {id} came as plain text"));
    assert!(matches!(service(87), ServiceAction::ForumTopicCreated(t) if t.title == "News"));
    assert_eq!(got[&87].message_thread_id, Some(87));
    assert!(matches!(service(88), ServiceAction::DeleteChatPhoto));
    assert!(matches!(service(89), ServiceAction::VideoChatEnded { duration: 60, .. }));
    let ServiceAction::UsersShared(users) = service(90) else { panic!("{:?}", service(90)) };
    assert_eq!((users.request_id, users.users.iter().map(|u| u.user_id).collect::<Vec<_>>()), (3, vec![9]));
    assert!(matches!(service(91), ServiceAction::GeneralForumTopicHidden));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_story_reply_and_a_poll_option_reply_keep_their_targets() {
    let mut story = sent(52, private(7), user(7, "Ann"), "story answer");
    story["reply_to_story"] = json!({ "chat": private(7), "id": 44 });
    let mut poll = sent(53, private(7), user(7, "Ann"), "poll answer");
    poll["reply_to_message"] = sent(12, private(7), user(8, "Bo"), "the poll");
    poll["reply_to_poll_option_id"] = json!("a");
    let stub = Stub::start(vec![update(33, "message", story), update(34, "message", poll)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let mut seen = messages(&client);
    let handle = run(&client);

    let mut got = BTreeMap::new();
    for _ in 0..2 {
        let m = one(&mut seen).await;
        got.insert(m.id, m);
    }
    let story = &got[&52];
    assert_eq!(
        (story.reply_to_story_id, story.reply_to_story_user_id, story.reply_to_message_id),
        (Some(44), Some(7), None)
    );
    let poll = &got[&53];
    assert_eq!((poll.reply_to_message_id, poll.reply_to_poll_option_id.clone()), (Some(12), Some(b"a".to_vec())));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_deleted_business_update_names_its_messages() {
    let deleted = json!({
        "business_connection_id": "conn-1",
        "chat": private(7),
        "message_ids": [10, 11],
    });
    let stub = Stub::start(vec![update(30, "deleted_business_messages", deleted)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let (tx, mut seen) = mpsc::unbounded_channel();
    client.on_deleted_business_messages(filters::all(), move |d: DeletedBusinessMessages| {
        let tx = tx.clone();
        async move {
            let _ = tx.send(d);
            Ok::<_, Error>(())
        }
    });
    let handle = run(&client);

    let deleted = one(&mut seen).await;
    assert_eq!(deleted.business_connection_id, "conn-1");
    assert_eq!((deleted.chat.id, deleted.message_ids), (7, vec![10, 11]));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_guest_message_keeps_its_query_and_caller() {
    let mut m = sent(5, group(-42), user(7, "Ann"), "hi");
    m["guest_query_id"] = json!("99");
    m["guest_bot_caller_user"] = user(8, "Caller");
    let stub = Stub::start(vec![update(31, "guest_message", m)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let (tx, mut seen) = mpsc::unbounded_channel();
    client.on_guest_message(filters::all(), move |g: GuestMessage| {
        let tx = tx.clone();
        async move {
            let _ = tx.send((g.query_id, g.message.text().to_owned(), g.caller_user.map(|u| u.id)));
            Ok::<_, Error>(())
        }
    });
    let handle = run(&client);

    assert_eq!(one(&mut seen).await, (99, "hi".to_owned(), Some(8)));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_paid_media_purchase_names_the_buyer_and_payload() {
    let purchase = json!({ "from": user(7, "Ann"), "paid_media_payload": "media-1" });
    let stub = Stub::start(vec![update(32, "purchased_paid_media", purchase)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let (tx, mut seen) = mpsc::unbounded_channel();
    client.on_purchased_paid_media(filters::all(), move |p: PurchasedPaidMedia| {
        let tx = tx.clone();
        async move {
            let _ = tx.send((p.from_user.id, p.payload.clone()));
            Ok::<_, Error>(())
        }
    });
    let handle = run(&client);

    assert_eq!(one(&mut seen).await, (7, "media-1".to_owned()));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_chat_boost_keeps_its_id_dates_and_source() {
    let boost = json!({
        "chat": supergroup(CHANNEL),
        "boost": {
            "boost_id": "b-1",
            "add_date": DATE,
            "expiration_date": DATE + 1000,
            "source": { "source": "premium", "user": user(7, "Ann") },
        },
    });
    let stub = Stub::start(vec![update(33, "chat_boost", boost)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let (tx, mut seen) = mpsc::unbounded_channel();
    client.on_chat_boost(filters::all(), move |b: ChatBoostUpdated| {
        let tx = tx.clone();
        async move {
            let source = match &b.boost.source {
                ChatBoostSource::Premium { user, .. } => user.id,
                other => panic!("not a premium boost: {other:?}"),
            };
            let dates = (b.chat.id, b.boost.boost_id.clone(), b.boost.add_date, b.boost.expiration_date, source);
            let _ = tx.send(dates);
            Ok::<_, Error>(())
        }
    });
    let handle = run(&client);

    assert_eq!(one(&mut seen).await, (CHANNEL, "b-1".to_owned(), DATE, DATE + 1000, 7));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_removed_chat_boost_keeps_its_id_and_date() {
    let boost = json!({
        "chat": supergroup(CHANNEL),
        "boost_id": "b-2",
        "remove_date": DATE,
        "source": { "source": "gift_code", "user": user(7, "Ann") },
    });
    let stub = Stub::start(vec![update(34, "removed_chat_boost", boost)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let (tx, mut seen) = mpsc::unbounded_channel();
    client.on_removed_chat_boost(filters::all(), move |b: ChatBoostRemoved| {
        let tx = tx.clone();
        async move {
            let source = match &b.source {
                ChatBoostSource::GiftCode { user, .. } => user.id,
                other => panic!("not a gift-code boost: {other:?}"),
            };
            let _ = tx.send((b.chat.id, b.boost_id.clone(), b.remove_date, source));
            Ok::<_, Error>(())
        }
    });
    let handle = run(&client);

    assert_eq!(one(&mut seen).await, (CHANNEL, "b-2".to_owned(), DATE, 7));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_subscription_change_reports_its_state() {
    let subscription = json!({
        "user": user(7, "Ann"),
        "invoice_payload": "plan",
        "state": "canceled",
    });
    let stub = Stub::start(vec![update(35, "subscription", subscription)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let (tx, mut seen) = mpsc::unbounded_channel();
    client.on_bot_subscription_updated(filters::all(), move |s: BotSubscriptionUpdated| {
        let tx = tx.clone();
        async move {
            let _ = tx.send((s.user.id, s.invoice_payload.clone(), s.state));
            Ok::<_, Error>(())
        }
    });
    let handle = run(&client);

    assert_eq!(one(&mut seen).await, (7, "plan".to_owned(), SubscriptionState::Canceled));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_managed_bot_names_its_owner_and_bot() {
    let managed = json!({ "user": user(8, "Owner"), "bot": bot(55) });
    let stub = Stub::start(vec![update(36, "managed_bot", managed)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let (tx, mut seen) = mpsc::unbounded_channel();
    client.on_managed_bot(filters::all(), move |m: ManagedBotUpdated| {
        let tx = tx.clone();
        async move {
            let _ = tx.send((m.user.id, m.bot.id));
            Ok::<_, Error>(())
        }
    });
    let handle = run(&client);

    assert_eq!(one(&mut seen).await, (8, 55));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_stopped_message_generation_keeps_its_draft() {
    let stopped = json!({ "chat": private(7), "message_thread_id": 3, "draft_id": 55 });
    let stub = Stub::start(vec![update(37, "stopped_message_generation", stopped)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let (tx, mut seen) = mpsc::unbounded_channel();
    client.on_message_generation_stopped(filters::all(), move |s: MessageGenerationStopped| {
        let tx = tx.clone();
        async move {
            let _ = tx.send((s.chat.id, s.message_thread_id, s.draft_id));
            Ok::<_, Error>(())
        }
    });
    let handle = run(&client);

    assert_eq!(one(&mut seen).await, (7, Some(3), 55));
    end(&client, handle).await;
}

#[tokio::test]
async fn a_shipping_query_keeps_its_address() {
    let query = json!({
        "id": "500",
        "from": user(7, "Ann"),
        "invoice_payload": "inv-1",
        "shipping_address": {
            "country_code": "DE",
            "state": "BE",
            "city": "Berlin",
            "street_line1": "Main 1",
            "street_line2": "Hinterhaus",
            "post_code": "10115",
        },
    });
    let stub = Stub::start(vec![update(38, "shipping_query", query)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let (tx, mut seen) = mpsc::unbounded_channel();
    client.on_shipping_query(filters::all(), move |q: ShippingQuery| {
        let tx = tx.clone();
        async move {
            let address = &q.shipping_address;
            let fields = (address.country_code.clone(), address.city.clone(), address.post_code.clone());
            let _ = tx.send((q.id, q.from_user.id, q.invoice_payload.clone(), fields));
            Ok::<_, Error>(())
        }
    });
    let handle = run(&client);

    assert_eq!(
        one(&mut seen).await,
        (500, 7, "inv-1".to_owned(), ("DE".to_owned(), "Berlin".to_owned(), "10115".to_owned()))
    );
    end(&client, handle).await;
}

#[tokio::test]
async fn a_pre_checkout_query_keeps_its_amount() {
    let query = json!({
        "id": "501",
        "from": user(7, "Ann"),
        "currency": "XTR",
        "total_amount": 150,
        "invoice_payload": "inv-2",
        "shipping_option_id": "std",
    });
    let stub = Stub::start(vec![update(39, "pre_checkout_query", query)]).await;
    let client = stub.client("bot_api_spec_updates").await;
    let (tx, mut seen) = mpsc::unbounded_channel();
    client.on_pre_checkout_query(filters::all(), move |q: PreCheckoutQuery| {
        let tx = tx.clone();
        async move {
            let fields = (q.id, q.from_user.id, q.currency.clone(), q.total_amount, q.shipping_option_id.clone());
            let _ = tx.send((fields, q.invoice_payload.clone()));
            Ok::<_, Error>(())
        }
    });
    let handle = run(&client);

    assert_eq!(one(&mut seen).await, ((501, 7, "XTR".to_owned(), 150, Some("std".to_owned())), "inv-2".to_owned()));
    end(&client, handle).await;
}

/// The poll must subscribe to every kind the dispatcher can hand to a handler: an explicit `allowed_updates` that
/// names them, or none at all, in which case Telegram leaves out only `chat_member`, `message_reaction` and
/// `message_reaction_count`. Every kind in `Update` has a handler, so every one must be asked for.
#[tokio::test]
async fn the_poll_asks_for_every_kind_the_dispatcher_handles() {
    const HANDLED: [&str; 29] = [
        "message",
        "edited_message",
        "channel_post",
        "edited_channel_post",
        "business_connection",
        "business_message",
        "edited_business_message",
        "deleted_business_messages",
        "guest_message",
        "message_reaction",
        "message_reaction_count",
        "inline_query",
        "chosen_inline_result",
        "callback_query",
        "widget_query",
        "shared_widget_query",
        "shipping_query",
        "pre_checkout_query",
        "purchased_paid_media",
        "poll",
        "poll_answer",
        "my_chat_member",
        "chat_member",
        "chat_join_request",
        "chat_boost",
        "removed_chat_boost",
        "managed_bot",
        "subscription",
        "stopped_message_generation",
    ];
    const OFF_BY_DEFAULT: [&str; 3] = ["chat_member", "message_reaction", "message_reaction_count"];

    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_updates").await;
    let handle = run(&client);
    let call = stub.next_where(|call| call.method == "getUpdates").await;
    let allowed = call.body.get("allowed_updates").and_then(Value::as_array);
    for kind in HANDLED {
        let asked = match allowed {
            Some(list) => list.iter().any(|value| value.as_str() == Some(kind)),
            None => !OFF_BY_DEFAULT.contains(&kind),
        };
        assert!(asked, "{kind} is neither asked for nor on by default");
    }
    end(&client, handle).await;
}
