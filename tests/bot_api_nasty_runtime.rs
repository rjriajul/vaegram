//! Bot API mode's runtime edges, offline: both presses of one button, 429s on a text and a media send (which must
//! both be slept off), the `getUpdates` offset after a handler error or panic, a failed poll, handler order, the text
//! and caption limits, a refused file send, and what the webhook does with a repeated update id.
#![cfg(feature = "bot-api")]

mod bot_api_stub;

use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bot_api_stub::{Answer, Call, Stub, TOKEN, error, fixture, message, number, run, stopped, unix_now};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use vaegram::bot_api::{Webhook, WebhookResponse};
use vaegram::session::{RetryContext, RetryPolicy};
use vaegram::types::{FileSource, InputMedia};
use vaegram::{Client, Error, filters};

/// The chat every test's update comes from.
const USER: i64 = 7;
const SECRET: &str = "nasty_runtime-secret_1";
const SECRET_HEADER: &str = "X-Telegram-Bot-Api-Secret-Token";

/// An update carrying a text message in [`USER`]'s private chat.
fn update(update_id: i64, text: &str) -> Value {
    json!({
        "update_id": update_id,
        "message": {
            "message_id": update_id,
            "date": unix_now(),
            "chat": { "id": USER, "type": "private", "first_name": "Ann" },
            "from": { "id": USER, "is_bot": false, "first_name": "Ann" },
            "text": text
        }
    })
}

/// A stub answer for the tests that give none of their own.
fn plain() -> Answer {
    Arc::new(|_: &Call| -> Option<Result<Value, Value>> { None })
}

/// A handler that sends every message's text to the receiver this returns.
fn collect_texts(client: &Client) -> mpsc::UnboundedReceiver<String> {
    let (tx, texts) = mpsc::unbounded_channel();
    client.on_message(filters::all(), move |m| {
        let tx = tx.clone();
        async move {
            let _ = tx.send(m.text().to_owned());
            Ok::<_, Error>(())
        }
    });
    texts
}

async fn next_text(texts: &mut mpsc::UnboundedReceiver<String>) -> String {
    tokio::time::timeout(Duration::from_secs(10), texts.recv()).await.expect("no message in time").unwrap()
}

/// The `offset` of the next `getUpdates` body, in the order the polls went out.
async fn next_poll_offset(stub: &mut Stub) -> i64 {
    let call = stub.next_where(|call| call.method == "getUpdates").await;
    number(&call.body["offset"])
}

/// A client in Bot API mode with one chat's handlers run one update at a time, as an app that needs order sets it.
async fn ordered_client(url: &str) -> Client {
    Client::builder("bot_api_nasty_runtime", 1, "hash")
        .bot_api(TOKEN)
        .bot_api_url(url)
        .catch_up(true)
        .ordered(true)
        .start()
        .await
        .unwrap()
}

/// A handler that holds the message "first" until the returned gate is opened, and sends every message's text on.
fn gated_handler(client: &Client) -> (Arc<Notify>, Arc<Notify>, mpsc::UnboundedReceiver<String>) {
    let gate = Arc::new(Notify::new());
    let started = Arc::new(Notify::new());
    let (tx, texts) = mpsc::unbounded_channel();
    let (held, began) = (gate.clone(), started.clone());
    client.on_message(filters::all(), move |m| {
        let (held, began, tx) = (held.clone(), began.clone(), tx.clone());
        async move {
            if m.text() == "first" {
                began.notify_one();
                held.notified().await;
            }
            let _ = tx.send(m.text().to_owned());
            Ok::<_, Error>(())
        }
    });
    (gate, started, texts)
}

/// Delivers `body` with the right secret as Telegram does: again while the receiver answers 503.
async fn deliver(webhook: &Webhook, body: &[u8]) -> WebhookResponse {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match webhook.handle(body, [(SECRET_HEADER, SECRET)]).await {
                WebhookResponse::Unavailable => tokio::time::sleep(Duration::from_millis(20)).await,
                answer => return answer,
            }
        }
    })
    .await
    .expect("the receiver never took the update")
}

// Two presses of one button are two updates with two query ids; the handler answers each, and the id goes back
// as the string Telegram sent.
#[tokio::test]
async fn both_presses_of_one_button_get_an_answer() {
    let mut second = fixture("update-callback-query.json");
    second["update_id"] = json!(900000007);
    second["callback_query"]["id"] = json!("4382901234567890199");
    let polls = vec![vec![fixture("update-callback-query.json"), second]];
    let mut stub = Stub::with(polls, plain()).await;
    let client = stub.client("bot_api_nasty_runtime").await;
    client.on_callback_query(filters::all(), |q| async move { q.answer().text("ok").await });
    let handle = run(&client);

    let mut ids = Vec::new();
    for _ in 0..2 {
        let call = stub.next_where(|call| call.method == "answerCallbackQuery").await;
        let id = &call.body["callback_query_id"];
        assert!(id.is_string(), "the id went back as {id:?}");
        assert_eq!(call.body["text"], "ok");
        ids.push(id.as_str().unwrap().to_owned());
    }
    ids.sort();
    assert_eq!(ids, ["4382901234567890123", "4382901234567890199"]);

    client.stop();
    stopped(handle).await.unwrap();
}

// A 429 from sendMessage is slept off by the default retry policy and the message sent again.
#[tokio::test]
async fn a_429_on_a_text_send_is_slept_off_and_sent_again() {
    let sends = Arc::new(Mutex::new(Vec::<Instant>::new()));
    let record = sends.clone();
    let answer = Arc::new(move |call: &Call| -> Option<Result<Value, Value>> {
        if call.method != "sendMessage" {
            return None;
        }
        let mut seen = record.lock().unwrap();
        seen.push(Instant::now());
        if seen.len() == 1 {
            return Some(Err(json!({
                "ok": false,
                "error_code": 429,
                "description": "Too Many Requests: retry after 1",
                "parameters": { "retry_after": 1 }
            })));
        }
        None
    });
    let stub = Stub::with(vec![], answer).await;
    let client = stub.client("bot_api_nasty_runtime").await;

    client.send_message(USER, "hello").await.unwrap();

    let times = sends.lock().unwrap().clone();
    let sent = times.len();
    assert_eq!(sent, 2, "the send went out {sent} times");
    let gap = times[1] - times[0];
    assert!(gap >= Duration::from_millis(900), "the retry came after {gap:?}");
}

// A wait over the 60 second default threshold is handed to the caller as 420 FLOOD_WAIT_61, unslept.
#[tokio::test]
async fn a_429_longer_than_the_sleep_threshold_goes_to_the_caller() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let answer = Arc::new(move |call: &Call| -> Option<Result<Value, Value>> {
        if call.method != "sendMessage" {
            return None;
        }
        count.fetch_add(1, Ordering::SeqCst);
        Some(Err(json!({
            "ok": false,
            "error_code": 429,
            "description": "Too Many Requests: retry after 61",
            "parameters": { "retry_after": 61 }
        })))
    });
    let stub = Stub::with(vec![], answer).await;
    let client = stub.client("bot_api_nasty_runtime").await;

    let Err(error) = client.send_message(USER, "hello").await else { panic!("the send succeeded") };
    let rpc = error.rpc().expect("a 429 is an rpc error");
    assert_eq!(rpc.code, 420, "a retry_after becomes FLOOD_WAIT");
    assert_eq!(rpc.name, "FLOOD_WAIT");
    assert_eq!(rpc.flood_wait(), Some(Duration::from_secs(61)));
    assert!(error.to_string().contains("FLOOD_WAIT_61"), "{error}");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "a wait over the threshold was slept off");
}

// A media send must follow the same flood policy as a text one: the 429 is slept off and the photo sent again.
#[tokio::test]
async fn a_429_on_a_photo_send_is_slept_off_and_sent_again() {
    let sends = Arc::new(Mutex::new(Vec::<Instant>::new()));
    let record = sends.clone();
    let answer = Arc::new(move |call: &Call| -> Option<Result<Value, Value>> {
        if call.method != "sendPhoto" {
            return None;
        }
        let mut seen = record.lock().unwrap();
        seen.push(Instant::now());
        if seen.len() == 1 {
            return Some(Err(json!({
                "ok": false,
                "error_code": 429,
                "description": "Too Many Requests: retry after 1",
                "parameters": { "retry_after": 1 }
            })));
        }
        None
    });
    let stub = Stub::with(vec![], answer).await;
    let client = stub.client("bot_api_nasty_runtime").await;
    let photo = FileSource::url("https://example.com/cat.jpg").unwrap();

    assert!(client.send_photo(USER, photo).await.is_ok(), "the photo send didn't retry after the 429");

    let times = sends.lock().unwrap().clone();
    let sent = times.len();
    assert_eq!(sent, 2, "the send went out {sent} times");
    let gap = times[1] - times[0];
    assert!(gap >= Duration::from_millis(900), "the retry came after {gap:?}");
}

// Every call that takes its own way to the Bot API follows that policy, not only the sends of one file.
#[tokio::test]
async fn a_429_on_an_album_a_media_edit_and_a_copy_is_slept_off_too() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let record = seen.clone();
    let answer = Arc::new(move |call: &Call| -> Option<Result<Value, Value>> {
        if !matches!(call.method.as_str(), "sendMediaGroup" | "editMessageMedia" | "copyMessage") {
            return None;
        }
        let mut seen = record.lock().unwrap();
        let first = !seen.contains(&call.method);
        seen.push(call.method.clone());
        if first {
            return Some(Err(json!({
                "ok": false,
                "error_code": 429,
                "description": "Too Many Requests: retry after 1",
                "parameters": { "retry_after": 1 }
            })));
        }
        (call.method == "sendMediaGroup").then(|| Ok(json!([message(1, &call.body), message(2, &call.body)])))
    });
    let stub = Stub::with(vec![], answer).await;
    let client = stub.client("bot_api_nasty_runtime").await;
    let photo = || InputMedia::photo(FileSource::url("https://example.com/cat.jpg").unwrap());

    let (album, edited, copied) = tokio::join!(
        async { client.send_media_group(USER, [photo(), photo()]).await },
        async { client.edit_message_media(USER, 50, photo()).await },
        async { client.copy_message(USER, USER, 50).await },
    );
    assert_eq!(album.unwrap().len(), 2);
    assert_eq!(edited.unwrap().id, 50);
    copied.unwrap();
    let mut seen = seen.lock().unwrap().clone();
    seen.sort();
    let twice = ["copyMessage", "copyMessage", "editMessageMedia", "editMessageMedia"];
    assert_eq!(seen, [&twice[..], &["sendMediaGroup", "sendMediaGroup"]].concat());
}

// Each try sends the file as it is then: one replaced by a longer one during the wait isn't cut to the old length.
#[tokio::test]
async fn a_file_replaced_before_the_retry_goes_whole() {
    let path = std::env::temp_dir().join(format!("vaegram-replaced-{}.txt", std::process::id()));
    std::fs::write(&path, b"short").unwrap();
    let replaced = path.clone();
    let tries = Arc::new(AtomicUsize::new(0));
    let answer = Arc::new(move |call: &Call| -> Option<Result<Value, Value>> {
        if call.method != "sendDocument" || tries.fetch_add(1, Ordering::SeqCst) > 0 {
            return None;
        }
        std::fs::write(&replaced, b"a good deal longer").unwrap();
        Some(Err(json!({
            "ok": false,
            "error_code": 429,
            "description": "Too Many Requests: retry after 1",
            "parameters": { "retry_after": 1 }
        })))
    });
    let mut stub = Stub::with(vec![], answer).await;
    let client = stub.client("bot_api_nasty_runtime").await;

    let sent = client.send_document(USER, &path).await;
    std::fs::remove_file(&path).unwrap();
    sent.unwrap();
    assert_eq!(stub.next().await.files[0].data, b"short");
    assert_eq!(stub.next().await.files[0].data, b"a good deal longer");
}

/// Sends a request that failed with an I/O error twice more.
struct TwiceMore;

impl RetryPolicy for TwiceMore {
    fn should_retry(&self, ctx: &RetryContext<'_>) -> ControlFlow<(), Duration> {
        if matches!(ctx.error, Error::Io(_)) && ctx.fail_count <= 2 {
            return ControlFlow::Continue(Duration::ZERO);
        }
        ControlFlow::Break(())
    }
}

// Telegram posted the message, only its answer can't be read: sending it again would post it twice, whatever the policy.
#[tokio::test]
async fn a_send_whose_answer_can_t_be_read_is_not_repeated() {
    let sends = Arc::new(AtomicUsize::new(0));
    let count = sends.clone();
    let answer = Arc::new(move |call: &Call| -> Option<Result<Value, Value>> {
        ["sendPhoto", "sendMessage"].contains(&call.method.as_str()).then(|| {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(json!({}))
        })
    });
    let stub = Stub::with(vec![], answer).await;
    let client = Client::builder("bot_api_nasty_runtime", 1, "hash")
        .bot_api(TOKEN)
        .bot_api_url(&stub.url)
        .retry_policy(TwiceMore)
        .start()
        .await
        .unwrap();
    let photo = FileSource::url("https://example.com/cat.jpg").unwrap();

    let Err(error) = client.send_photo(USER, photo).await else { panic!("the answer was read") };
    assert!(matches!(error, Error::Io(_)), "{error:?}");
    assert_eq!(sends.swap(0, Ordering::SeqCst), 1, "the photo was posted again");
    let Err(error) = client.send_message(USER, "hi").await else { panic!("the answer was read") };
    assert!(matches!(error, Error::Io(_)), "{error:?}");
    assert_eq!(sends.load(Ordering::SeqCst), 1, "the text was posted again");
}

// The Bot API edits a text and a caption by two methods. Once an answer told which one a message takes, the next edit
// asks for that one alone, and a wrong guess still ends in the right edit.
#[tokio::test]
async fn the_second_edit_of_a_caption_takes_one_request() {
    let is_text = Arc::new(AtomicBool::new(false));
    let turned = is_text.clone();
    let answer = Arc::new(move |call: &Call| -> Option<Result<Value, Value>> {
        let refused = match (call.method.as_str(), turned.load(Ordering::SeqCst)) {
            ("editMessageText", false) => "Bad Request: there is no text in the message to edit",
            ("editMessageCaption", true) => "Bad Request: there is no caption in the message to edit",
            _ => return None,
        };
        Some(Err(error(400, refused)))
    });
    let mut stub = Stub::with(vec![], answer).await;
    let client = stub.client("bot_api_nasty_runtime").await;

    client.edit_message_caption(USER, 50, "one").await.unwrap();
    client.edit_message_caption(USER, 50, "two").await.unwrap();
    is_text.store(true, Ordering::SeqCst);
    client.edit_message_text(USER, 50, "three").await.unwrap();
    client.edit_message_text(USER, 50, "four").await.unwrap();

    let mut calls = Vec::new();
    for _ in 0..6 {
        let call = stub.next().await;
        let text = call.body.get("text").or(call.body.get("caption")).cloned().unwrap_or_default();
        calls.push((call.method, text.as_str().unwrap_or_default().to_owned()));
    }
    let calls: Vec<_> = calls.iter().map(|(method, text)| (method.as_str(), text.as_str())).collect();
    let expected = [
        ("editMessageText", "one"),
        ("editMessageCaption", "one"),
        ("editMessageCaption", "two"),
        ("editMessageCaption", "three"),
        ("editMessageText", "three"),
        ("editMessageText", "four"),
    ];
    assert_eq!(calls, expected);
}

// Users are looked up several at once; each still comes back in its own place, and an unknown one as `None`.
#[tokio::test]
async fn users_looked_up_together_come_back_in_order() {
    let answer = Arc::new(|call: &Call| -> Option<Result<Value, Value>> {
        let unknown = call.method == "getChat" && number(&call.body["chat_id"]) == 13;
        unknown.then(|| Err(error(400, "Bad Request: chat not found")))
    });
    let stub = Stub::with(vec![], answer).await;
    let client = stub.client("bot_api_nasty_runtime").await;

    let users = client.get_users(1..=20i64).await.unwrap();
    let ids: Vec<i64> = users.iter().map(|user| user.as_ref().map_or(0, |user| user.id)).collect();
    let expected: Vec<i64> = (1..=20).map(|id| if id == 13 { 0 } else { id }).collect();
    assert_eq!(ids, expected);
}

// The next poll's offset is one past the highest update id of the batch it took.
#[tokio::test]
async fn the_poll_asks_from_one_past_the_highest_update_id_of_the_batch() {
    let mut stub = Stub::with(vec![vec![update(5, "one"), update(6, "two")]], plain()).await;
    let client = stub.client("bot_api_nasty_runtime").await;
    let mut texts = collect_texts(&client);
    let handle = run(&client);

    let mut seen = vec![next_text(&mut texts).await, next_text(&mut texts).await];
    seen.sort();
    assert_eq!(seen, ["one", "two"]);

    assert_eq!(next_poll_offset(&mut stub).await, 0);
    assert_eq!(next_poll_offset(&mut stub).await, 7);

    client.stop();
    stopped(handle).await.unwrap();
}

// A handler error doesn't stop the update from being confirmed: the next poll asks past it.
#[tokio::test]
async fn an_update_whose_handler_failed_is_still_confirmed() {
    let mut stub = Stub::with(vec![vec![update(5, "boom")]], plain()).await;
    let client = stub.client("bot_api_nasty_runtime").await;
    client.on_message(filters::all(), |_m| async move {
        Err::<(), _>(Error::InvalidArgument("the handler failed on purpose"))
    });
    let (tx, mut errors) = mpsc::unbounded_channel();
    client.on_error(move |error| {
        let tx = tx.clone();
        async move {
            let _ = tx.send(error.error.to_string());
        }
    });
    let handle = run(&client);

    let failed = tokio::time::timeout(Duration::from_secs(10), errors.recv()).await.expect("no error in time");
    assert!(failed.unwrap().contains("failed on purpose"));

    assert_eq!(next_poll_offset(&mut stub).await, 0);
    assert_eq!(next_poll_offset(&mut stub).await, 6, "the failed update wasn't confirmed");

    client.stop();
    stopped(handle).await.unwrap();
}

// A panicking handler is caught, its update confirmed, and the next update of the batch still handled.
#[tokio::test]
async fn an_update_whose_handler_panicked_is_still_confirmed_and_the_later_one_runs() {
    let mut stub = Stub::with(vec![vec![update(1, "boom"), update(2, "later")]], plain()).await;
    let client = stub.client("bot_api_nasty_runtime").await;
    let (tx, mut texts) = mpsc::unbounded_channel();
    client.on_message(filters::all(), move |m| {
        let tx = tx.clone();
        async move {
            if m.text() == "boom" {
                panic!("a handler panicking on purpose");
            }
            let _ = tx.send(m.text().to_owned());
            Ok::<_, Error>(())
        }
    });
    let handle = run(&client);

    assert_eq!(next_text(&mut texts).await, "later");

    assert_eq!(next_poll_offset(&mut stub).await, 0);
    assert_eq!(next_poll_offset(&mut stub).await, 3, "the panicking update wasn't confirmed");

    client.stop();
    stopped(handle).await.unwrap();
}

// A 500 on getUpdates is retried after a pause, from the same offset, and the updates still arrive.
#[tokio::test]
async fn a_500_from_get_updates_is_retried_and_updates_still_arrive() {
    let polls = Arc::new(AtomicUsize::new(0));
    let count = polls.clone();
    let answer = Arc::new(move |call: &Call| -> Option<Result<Value, Value>> {
        if call.method == "getUpdates" && count.fetch_add(1, Ordering::SeqCst) == 0 {
            return Some(Err(error(500, "Internal Server Error")));
        }
        None
    });
    let mut stub = Stub::with(vec![vec![update(1, "after the 500")]], answer).await;
    let client = stub.client("bot_api_nasty_runtime").await;
    let mut texts = collect_texts(&client);
    let handle = run(&client);

    assert_eq!(next_text(&mut texts).await, "after the 500");

    assert_eq!(next_poll_offset(&mut stub).await, 0);
    assert_eq!(next_poll_offset(&mut stub).await, 0, "the failed poll moved the offset");
    assert_eq!(next_poll_offset(&mut stub).await, 2);

    client.stop();
    stopped(handle).await.unwrap();
}

// With ordering on, one chat's updates run one at a time in arrival order.
#[tokio::test]
async fn ordered_handlers_run_one_chats_updates_one_at_a_time_in_arrival_order() {
    let stub = Stub::with(vec![vec![update(1, "first"), update(2, "second")]], plain()).await;
    let client = ordered_client(&stub.url).await;
    let (gate, started, mut texts) = gated_handler(&client);
    let handle = run(&client);

    started.notified().await;
    let early = tokio::time::timeout(Duration::from_millis(300), texts.recv()).await;
    assert!(early.is_err(), "the next update ran while the first chat's handler was held");

    gate.notify_one();
    assert_eq!(next_text(&mut texts).await, "first");
    assert_eq!(next_text(&mut texts).await, "second");

    client.stop();
    stopped(handle).await.unwrap();
}

// Without ordering, which is the default, one chat's updates run at the same time.
#[tokio::test]
async fn without_ordered_two_updates_of_one_chat_run_at_once() {
    let stub = Stub::with(vec![vec![update(1, "first"), update(2, "second")]], plain()).await;
    let client = stub.client("bot_api_nasty_runtime").await;
    let (gate, started, mut texts) = gated_handler(&client);
    let handle = run(&client);

    started.notified().await;
    assert_eq!(next_text(&mut texts).await, "second", "the second update waited for the first chat's handler");

    gate.notify_one();
    assert_eq!(next_text(&mut texts).await, "first");

    client.stop();
    stopped(handle).await.unwrap();
}

// A text over the Bot API's 4096 character limit is sent as it is; Telegram, not the client, refuses it.
#[tokio::test]
async fn a_message_over_the_text_limit_is_sent_as_it_is() {
    let mut stub = Stub::with(vec![], plain()).await;
    let client = stub.client("bot_api_nasty_runtime").await;

    client.send_message(USER, "x".repeat(4097)).await.unwrap();

    let call = stub.next().await;
    assert_eq!(call.method, "sendMessage");
    assert_eq!(call.body["text"].as_str().unwrap().chars().count(), 4097, "vaegram split or shortened the text");
}

// A caption over the Bot API's 1024 character limit is sent as it is too.
#[tokio::test]
async fn a_caption_over_the_media_limit_is_sent_as_it_is() {
    let mut stub = Stub::with(vec![], plain()).await;
    let client = stub.client("bot_api_nasty_runtime").await;
    let photo = FileSource::url("https://example.com/cat.jpg").unwrap();

    client.send_photo(USER, photo).caption("c".repeat(1025)).await.unwrap();

    let call = stub.next().await;
    assert_eq!(call.method, "sendPhoto");
    assert_eq!(call.body["photo"], "https://example.com/cat.jpg");
    assert_eq!(call.body["caption"].as_str().unwrap().chars().count(), 1025, "vaegram shortened the caption");
}

// A refused file id or URL comes back as the RPC error Telegram answered with.
#[tokio::test]
async fn a_file_send_refused_for_a_wrong_identifier_comes_back_as_rpc() {
    let answer = Arc::new(|call: &Call| -> Option<Result<Value, Value>> {
        if call.method == "sendPhoto" {
            return Some(Err(error(400, "Bad Request: wrong file identifier/HTTP URL specified")));
        }
        None
    });
    let stub = Stub::with(vec![], answer).await;
    let client = stub.client("bot_api_nasty_runtime").await;
    let photo = FileSource::url("https://example.com/gone.jpg").unwrap();

    let Err(error) = client.send_photo(USER, photo).await else { panic!("the send succeeded") };
    let rpc = error.rpc().expect("a 400 is an rpc error");
    assert_eq!(rpc.code, 400);
    assert_eq!(rpc.name, "WRONG_FILE_IDENTIFIER_HTTP_URL_SPECIFIED");
    assert!(error.is("WRONG_FILE_IDENTIFIER_HTTP_URL_SPECIFIED"));
}

// The webhook remembers recent update ids: the second sample, the same id with the same body, runs nothing, and a
// wrong secret token is refused before anything is read.
#[tokio::test]
async fn a_webhook_drops_a_repeated_update_id_and_refuses_a_wrong_secret() {
    let stub = Stub::start(vec![]).await;
    let client = stub.client("bot_api_nasty_runtime").await;
    let mut texts = collect_texts(&client);
    let webhook = client.webhook(SECRET).unwrap();
    let runner = webhook.clone();
    let running = tokio::spawn(async move { runner.run().await });

    let first = serde_json::to_vec(&fixture("update-duplicate-a.json")).unwrap();
    let again = serde_json::to_vec(&fixture("update-duplicate-b.json")).unwrap();
    assert_eq!(deliver(&webhook, &first).await, WebhookResponse::Accepted);
    let repeated = deliver(&webhook, &again).await;
    assert_eq!((repeated, repeated.status()), (WebhookResponse::Duplicate, 200));

    let forged = webhook.handle(&again, [(SECRET_HEADER, "nasty_runtime-secret_2")]).await;
    assert_eq!((forged, forged.status()), (WebhookResponse::Unauthorized, 401));

    assert_eq!(next_text(&mut texts).await, "pay 5");
    let extra = tokio::time::timeout(Duration::from_millis(300), texts.recv()).await;
    assert!(extra.is_err(), "the repeated update id ran its handler twice");

    client.stop();
    stopped(running).await.unwrap();
}
