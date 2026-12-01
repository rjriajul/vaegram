//! Updates with awkward content in Bot API mode: right-to-left names, a missing username, empty text, a photo with no
//! caption, text at the size limit, an ephemeral message, callback queries (regular and inline) and widget queries.
//! Each sample is fed through `getUpdates` to a running client; the handler's reply is checked as it goes out.
#![cfg(feature = "bot-api")]
mod bot_api_stub;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bot_api_stub::{Stub, fixture, number, run, stopped};
use serde_json::json;
use tokio::sync::mpsc;
use vaegram::Error;
use vaegram::filters;
use vaegram::types::{CallbackQuery, Message, ServiceAction, SharedWidgetQuery, WidgetQuery};

const STORE: &str = "bot_api_nasty_updates";
/// A well-formed inline message id: the base64url of a 24-byte inline id, as Telegram sends.
const INLINE: &str = "AgAAABXNWwcAAAAAKgAAAE-XIcX_____";
/// A photo file id the library decodes (its own `file_id` tests round-trip this one).
const PHOTO: &str = "AgACAgIAAxkBAAIENGfeY4AfRquwTL2LpDrzqvFMVNt_AAIG9DEbXX3wSq3oI7t_PqQGAQADAgADbQADNgQ";

/// The full name the RTL sample's sender has, as its two fields join.
fn rtl_name(update: &serde_json::Value) -> String {
    let from = &update["message"]["from"];
    format!("{} {}", from["first_name"].as_str().unwrap(), from["last_name"].as_str().unwrap())
}

#[tokio::test]
async fn a_name_with_rtl_and_zero_width_characters_arrives_byte_for_byte() {
    let update = fixture("update-long-name-rtl.json");
    let expected_text = update["message"]["text"].as_str().unwrap().to_owned();
    let expected_name = rtl_name(&update);
    let mut stub = Stub::start(vec![update]).await;
    let client = stub.client(STORE).await;

    let seen = Arc::new(Mutex::new(None::<(String, String)>));
    let sink = seen.clone();
    client.on_message(filters::all(), move |m: Message| {
        let sink = sink.clone();
        async move {
            let name = m.from_user.as_ref().map(|u| u.full_name()).unwrap_or_default();
            *sink.lock().unwrap() = Some((m.text().to_owned(), name));
            m.reply("ok").await
        }
    });
    let handle = run(&client);

    let call = stub.next().await;
    assert_eq!(call.method, "sendMessage");
    assert_eq!(call.body["text"], json!("ok"));
    let (text, name) = seen.lock().unwrap().clone().expect("the message reached a handler");
    assert_eq!(text, expected_text);
    assert_eq!(name, expected_name);

    client.stop();
    stopped(handle).await.unwrap();
}

#[tokio::test]
async fn a_mention_reply_is_aligned_in_utf16_units() {
    let update = fixture("update-long-name-rtl.json");
    let name = rtl_name(&update);
    let name_units = i64::try_from(name.encode_utf16().count()).unwrap();
    let user_id = update["message"]["from"]["id"].as_i64().unwrap();
    let mut stub = Stub::start(vec![update]).await;
    let client = stub.client(STORE).await;

    client.on_message(filters::all(), |m: Message| async move {
        let user = m.from_user.clone().expect("the sample has a sender");
        m.reply(user.mention()).await
    });
    let handle = run(&client);

    let call = stub.next().await;
    assert_eq!(call.method, "sendMessage");
    // The reply sends the name itself, not a `@username`, so the zero-width and bidi characters survive.
    assert_eq!(call.body["text"], json!(name));
    let entities = call.body["entities"].as_array().expect("a mention entity").clone();
    assert_eq!(entities.len(), 1);
    assert_eq!(entities[0]["type"], json!("text_mention"));
    assert_eq!(entities[0]["offset"], json!(0));
    // A code point outside the BMP counts twice, as the Bot API counts it.
    assert_eq!(entities[0]["length"], json!(name_units));
    assert_eq!(entities[0]["user"]["id"], json!(user_id));

    client.stop();
    stopped(handle).await.unwrap();
}

#[tokio::test]
async fn an_html_mention_reply_escapes_the_name_and_keeps_its_entity() {
    let name = "A <b> & C \u{202e} \u{200b}";
    let user = 777_i64;
    let update = json!({
        "update_id": 900000020,
        "message": {
            "message_id": 1020,
            "from": { "id": user, "is_bot": false, "first_name": name },
            "chat": { "id": user, "type": "private", "first_name": name },
            "date": 1790000100,
            "text": "hello"
        }
    });
    let name_units = i64::try_from(name.encode_utf16().count()).unwrap();
    let mut stub = Stub::start(vec![update]).await;
    let client = stub.client(STORE).await;

    client.on_message(filters::all(), |m: Message| async move {
        let user = m.from_user.clone().expect("the sample has a sender");
        // The name is escaped for HTML, parsed again, and sent as a mention.
        m.reply(user.mention().to_html()).html().await
    });
    let handle = run(&client);

    let call = stub.next().await;
    assert_eq!(call.method, "sendMessage");
    assert_eq!(call.body["text"], json!(name));
    let entities = call.body["entities"].as_array().expect("a mention entity").clone();
    assert_eq!(
        (entities[0]["type"].clone(), entities[0]["offset"].clone(), entities[0]["length"].clone()),
        (json!("text_mention"), json!(0), json!(name_units))
    );
    assert_eq!(entities[0]["user"]["id"], json!(user));

    client.stop();
    stopped(handle).await.unwrap();
}

#[tokio::test]
async fn a_user_without_a_username_is_mentioned_by_id() {
    let update = fixture("update-no-username.json");
    let user_id = update["message"]["from"]["id"].as_i64().unwrap();
    let mut stub = Stub::start(vec![update]).await;
    let client = stub.client(STORE).await;

    client.on_message(filters::all(), |m: Message| async move {
        let user = m.from_user.clone().expect("the sample has a sender");
        assert_eq!(user.username, None);
        assert_eq!(user.last_name, None);
        assert_eq!(user.full_name(), "Dana");
        m.reply(user.mention()).await
    });
    let handle = run(&client);

    let call = stub.next().await;
    assert_eq!(call.method, "sendMessage");
    assert_eq!(call.body["text"], json!("Dana"));
    assert!(!call.body["text"].as_str().unwrap().contains('@'));
    let entities = call.body["entities"].as_array().expect("a mention entity").clone();
    assert_eq!(entities[0]["type"], json!("text_mention"));
    assert_eq!(entities[0]["offset"], json!(0));
    assert_eq!(entities[0]["length"], json!(4));
    assert_eq!(entities[0]["user"]["id"], json!(user_id));

    client.stop();
    stopped(handle).await.unwrap();
}

#[tokio::test]
async fn an_empty_text_message_arrives_empty_and_passes_no_text_filter() {
    let update = fixture("update-empty-text.json");
    let mut stub = Stub::start(vec![update]).await;
    let client = stub.client(STORE).await;

    let seen = Arc::new(Mutex::new(None::<(String, bool)>));
    let sink = seen.clone();
    client.on_message(filters::all(), move |m: Message| {
        let sink = sink.clone();
        async move {
            *sink.lock().unwrap() = Some((m.text().to_owned(), m.entities().is_some()));
            m.reply("empty").await
        }
    });
    // An empty string is no text to send over, so this must not fire as well.
    client.on_message(filters::text(), |m: Message| async move { m.reply("text").await });
    let handle = run(&client);

    let first = stub.next().await;
    assert_eq!(first.method, "sendMessage");
    assert_eq!(first.body["text"], json!("empty"));
    assert!(stub.calls_within(Duration::from_millis(500)).await.is_empty(), "the text filter fired on an empty text");
    let (text, has_entities) = seen.lock().unwrap().clone().expect("the message reached a handler");
    assert_eq!(text, "");
    assert!(!has_entities);

    client.stop();
    stopped(handle).await.unwrap();
}

#[tokio::test]
async fn a_photo_with_a_decodable_file_id_routes_as_a_photo_with_empty_text() {
    let update = json!({
        "update_id": 900000022,
        "message": {
            "message_id": 1022,
            "from": { "id": 111000022, "is_bot": false, "first_name": "Foo" },
            "chat": { "id": 111000022, "type": "private", "first_name": "Foo" },
            "date": 1790000110,
            "photo": [
                { "file_id": PHOTO, "file_unique_id": "AQADfake01", "width": 320, "height": 180, "file_size": 15234 }
            ]
        }
    });
    let mut stub = Stub::start(vec![update]).await;
    let client = stub.client(STORE).await;

    client.on_message(filters::photo(), |m: Message| async move {
        let answer = format!("text={:?} caption={:?}", m.text(), m.caption());
        m.reply(answer).await
    });
    let handle = run(&client);

    let calls = stub.calls_within(Duration::from_millis(500)).await;
    assert_eq!(calls.len(), 1, "a photo with a decodable id reached no photo handler: {calls:?}");
    assert_eq!(calls[0].method, "sendMessage");
    assert_eq!(calls[0].body["text"], json!("text=\"\" caption=None"));

    client.stop();
    stopped(handle).await.unwrap();
}

#[tokio::test]
async fn a_text_at_the_limit_keeps_its_utf16_entity_aligned() {
    let update = fixture("update-text-at-limit.json");
    let expected = update["message"]["text"].as_str().unwrap().to_owned();
    let prefix = expected.strip_suffix('🙂').expect("the sample ends with an emoji").to_owned();
    let mut stub = Stub::start(vec![update]).await;
    let client = stub.client(STORE).await;

    type Seen = (usize, usize, Option<Vec<(i32, i32)>>, String);
    let seen = Arc::new(Mutex::new(None::<Seen>));
    let sink = seen.clone();
    client.on_message(filters::all(), move |m: Message| {
        let sink = sink.clone();
        async move {
            let text = m.text();
            let entities = m.entities().map(|list| list.iter().map(|e| (e.offset, e.length)).collect());
            *sink.lock().unwrap() = Some((text.chars().count(), text.encode_utf16().count(), entities, m.html_text()));
            m.reply("ok").await
        }
    });
    let handle = run(&client);

    let call = stub.next().await;
    assert_eq!(call.method, "sendMessage");
    let (chars, units, entities, html) = seen.lock().unwrap().clone().expect("the message reached a handler");
    assert_eq!(chars, 4095);
    assert_eq!(units, 4096);
    // The emoji is two UTF-16 units at the very end, and the entity covers exactly those.
    assert_eq!(entities, Some(vec![(4094, 2)]));
    assert_eq!(html, format!("{prefix}<b>🙂</b>"));

    client.stop();
    stopped(handle).await.unwrap();
}

#[tokio::test]
async fn a_reply_to_an_ephemeral_message_names_its_ephemeral_id() {
    let update = fixture("update-ephemeral-message.json");
    let mut stub = Stub::start(vec![update]).await;
    let client = stub.client(STORE).await;

    // Whichever kind of handler gets the update, it answers with one ephemeral reply.
    client.on_message(filters::all(), |m: Message| async move { m.reply("hi").await });
    client.on_ephemeral_message(filters::all(), |m| async move { m.reply("hi").await });
    let handle = run(&client);

    let calls = stub.calls_within(Duration::from_millis(500)).await;
    assert_eq!(calls.len(), 1, "an ephemeral message made no reply: {calls:?}");
    let body = &calls[0].body;
    assert_eq!(
        body["reply_parameters"]["ephemeral_message_id"],
        json!(31),
        "the reply must name the ephemeral id: {body}"
    );
    assert_ne!(body["reply_parameters"]["message_id"], json!(0), "the reply targets message id 0: {body}");

    client.stop();
    stopped(handle).await.unwrap();
}

#[tokio::test]
async fn a_callback_query_is_answered_with_its_id_as_a_string() {
    let update = fixture("update-callback-query.json");
    let mut stub = Stub::start(vec![update]).await;
    let client = stub.client(STORE).await;

    type Seen = (Option<i32>, Option<i64>, String, bool);
    let seen = Arc::new(Mutex::new(None::<Seen>));
    let sink = seen.clone();
    client.on_callback_query(filters::data_prefix("order:"), move |q: CallbackQuery| {
        let sink = sink.clone();
        async move {
            *sink.lock().unwrap() =
                Some((q.message_id(), q.chat().map(|chat| chat.id), q.data.clone(), q.inline_message_id().is_none()));
            q.answer().text("done").await
        }
    });
    let handle = run(&client);

    let call = stub.next().await;
    assert_eq!(call.method, "answerCallbackQuery");
    assert_eq!(call.body["callback_query_id"], json!("4382901234567890123"));
    assert_eq!(number(&call.body["callback_query_id"]), 4382901234567890123);
    let (message_id, chat_id, data, no_inline) = seen.lock().unwrap().clone().expect("the query reached a handler");
    assert_eq!(
        (message_id, chat_id, data.as_str(), no_inline),
        (Some(2001), Some(111000006), "order:1042:confirm", true)
    );

    client.stop();
    stopped(handle).await.unwrap();
}

#[tokio::test]
async fn a_callback_query_with_an_inline_id_is_not_dropped() {
    let update = fixture("update-callback-inline-message-id.json");
    let mut stub = Stub::start(vec![update]).await;
    let client = stub.client(STORE).await;

    let seen = Arc::new(AtomicBool::new(false));
    let flag = seen.clone();
    client.on_callback_query(filters::all(), move |q: CallbackQuery| {
        flag.store(true, Ordering::SeqCst);
        async move { q.answer().await }
    });
    let handle = run(&client);

    let calls = stub.calls_within(Duration::from_millis(500)).await;
    assert!(seen.load(Ordering::SeqCst), "a callback query with an inline message id was dropped before its handler");
    assert_eq!(calls.len(), 1, "the callback query was not answered: {calls:?}");
    assert_eq!(calls[0].method, "answerCallbackQuery");
    assert_eq!(calls[0].body["callback_query_id"], json!("4382901234567890124"));

    client.stop();
    stopped(handle).await.unwrap();
}

#[tokio::test]
async fn an_inline_callback_edit_names_the_inline_message_id() {
    let update = json!({
        "update_id": 900000021,
        "callback_query": {
            "id": "4382901234567890125",
            "from": { "id": 111000006, "is_bot": false, "first_name": "Hana" },
            "inline_message_id": INLINE,
            "chat_instance": "-1234567890123456789",
            "data": "order:1042:confirm"
        }
    });
    let mut stub = Stub::start(vec![update]).await;
    let client = stub.client(STORE).await;

    let failure = Arc::new(Mutex::new(None::<String>));
    let sink = failure.clone();
    client.on_callback_query(filters::all(), move |q: CallbackQuery| {
        let sink = sink.clone();
        async move {
            assert_eq!(q.inline_message_id().map(|id| id.to_string()), Some(INLINE.to_owned()));
            assert!(q.chat().is_none() && q.message_id().is_none());
            if let Err(error) = q.edit_message_text("done").await {
                *sink.lock().unwrap() = Some(error.to_string());
            }
            Ok(())
        }
    });
    let handle = run(&client);

    let calls = stub.calls_within(Duration::from_millis(500)).await;
    let error = failure.lock().unwrap().clone();
    assert!(error.is_none(), "editing an inline message failed: {error:?}");
    assert_eq!(calls.len(), 1, "the inline edit made no request: {calls:?}");
    assert_eq!(calls[0].method, "editMessageText");
    assert_eq!(calls[0].body["inline_message_id"], json!(INLINE));
    assert!(calls[0].body.get("chat_id").is_none());
    assert!(calls[0].body.get("message_id").is_none());

    client.stop();
    stopped(handle).await.unwrap();
}

#[tokio::test]
async fn a_widget_query_reaches_its_handler_and_is_answered() {
    let update = fixture("update-widget-query.json");
    let mut stub = Stub::start(vec![update]).await;
    let client = stub.client(STORE).await;

    type Seen = (i64, Option<i64>, Option<i32>, Option<i64>, String);
    let seen = Arc::new(Mutex::new(None::<Seen>));
    let sink = seen.clone();
    client.on_widget_query(filters::all(), move |q: WidgetQuery| {
        let sink = sink.clone();
        async move {
            *sink.lock().unwrap() =
                Some((q.id, q.chat().map(|chat| chat.id), q.message_id(), q.widget_id, q.data.clone()));
            q.answer().data("ok").await
        }
    });
    let handle = run(&client);

    let calls = stub.calls_within(Duration::from_millis(500)).await;
    assert!(seen.lock().unwrap().is_some(), "a widget query reached no handler");
    assert_eq!(calls.len(), 1, "the widget query was not answered: {calls:?}");
    assert_eq!(calls[0].method, "answerWidgetQuery");
    assert_eq!(calls[0].body["widget_query_id"], json!("8123456789012345678"));
    assert_eq!(calls[0].body["data"], json!("ok"));
    let (id, chat_id, message_id, widget_id, data) = seen.lock().unwrap().clone().unwrap();
    assert_eq!(
        (id, chat_id, message_id, widget_id, data.as_str()),
        (8123456789012345678, Some(111000010), Some(4242), Some(7770011223344556677), "refresh")
    );

    client.stop();
    stopped(handle).await.unwrap();
}

#[tokio::test]
async fn a_shared_widget_query_reaches_its_handler() {
    let update = fixture("update-shared-widget-query.json");
    let mut stub = Stub::start(vec![update]).await;
    let client = stub.client(STORE).await;

    let seen = Arc::new(Mutex::new(None::<(i64, i64, String)>));
    let sink = seen.clone();
    client.on_shared_widget_query(filters::all(), move |q: SharedWidgetQuery| {
        let sink = sink.clone();
        async move {
            *sink.lock().unwrap() = Some((q.id, q.widget_id, q.data.clone()));
            q.answer().data("ok").await
        }
    });
    let handle = run(&client);

    let calls = stub.calls_within(Duration::from_millis(500)).await;
    assert!(seen.lock().unwrap().is_some(), "a shared widget query reached no handler");
    assert_eq!(calls.len(), 1, "the shared widget query was not answered: {calls:?}");
    assert_eq!(calls[0].method, "answerWidgetQuery");
    assert_eq!(calls[0].body["widget_query_id"], json!("8123456789012340002"));
    let (id, widget_id, data) = seen.lock().unwrap().clone().unwrap();
    assert_eq!((id, widget_id, data.as_str()), (8123456789012340002, 7770011223344556677, "vote:2"));

    client.stop();
    stopped(handle).await.unwrap();
}

#[tokio::test]
async fn a_hostile_chat_id_wraps_instead_of_panicking_the_poll() {
    let hostile = json!({
        "update_id": 900000030,
        "message": {
            "message_id": 1030,
            "from": { "id": 111000030, "is_bot": false, "first_name": "Foo" },
            "chat": { "id": -111000030, "type": "group", "title": "Group" },
            "date": 1790000130,
            "migrate_to_chat_id": i64::MAX,
        }
    });
    let after = json!({
        "update_id": 900000031,
        "message": {
            "message_id": 1031,
            "from": { "id": 111000030, "is_bot": false, "first_name": "Foo" },
            "chat": { "id": -111000030, "type": "group", "title": "Group" },
            "date": 1790000131,
            "text": "after"
        }
    });
    let stub = Stub::start(vec![hostile, after]).await;
    let client = stub.client(STORE).await;

    let (tx, mut seen) = mpsc::unbounded_channel();
    client.on_message(filters::all(), move |m: Message| {
        let tx = tx.clone();
        async move {
            let _ = tx.send((m.id, m.service));
            Ok::<_, Error>(())
        }
    });
    let handle = run(&client);

    async fn next(seen: &mut mpsc::UnboundedReceiver<(i32, Option<ServiceAction>)>) -> (i32, Option<ServiceAction>) {
        tokio::time::timeout(Duration::from_secs(5), seen.recv())
            .await
            .expect("no handler ran")
            .expect("the channel closed")
    }
    // A hostile server can put any `i64` here, though ids have at most 52 significant bits
    // (https://core.telegram.org/api/bots/ids). `-CHANNEL_OFFSET - i64::MAX` is below `i64::MIN`, so the old code
    // overflows and panics; the value wraps instead, which breaks the round trip, so only its arrival is asserted.
    let (id, service) = next(&mut seen).await;
    assert_eq!(id, 1030);
    assert!(matches!(service, Some(ServiceAction::MigrateToChatId(_))));
    // The polling task kept going: the message after the hostile one still arrives.
    let (id, service) = next(&mut seen).await;
    assert_eq!((id, service), (1031, None));

    client.stop();
    stopped(handle).await.unwrap();
}
