//! What Bot API mode costs beside the network, against an HTTP server on this machine that has its answers ready:
//! `cargo bench --bench bot_api --features bot-api`. Each case runs several times, so the spread shows.

#[path = "support/timing.rs"]
mod timing;

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::runtime::Runtime;
use vaegram::bot_api::raw::methods::GetUpdates;
use vaegram::bot_api::{BotApi, InputFile, Request, WebhookResponse};
use vaegram::types::Upload;
use vaegram::{Client, Error, filters};

const TOKEN: &str = "123:ABC";
const SECRET: &str = "bench-secret";
const GROUP: i64 = -1_000_000_000_042;
const REPEATS: usize = 3;
/// What one `getUpdates` answers with at most.
const BATCH: usize = 100;
const BATCHES: usize = 100;
const UPLOAD: usize = 32 << 20;
const AWAY: Duration = Duration::from_millis(5);

/// The body a method is answered with; `None` leaves the request open, as a long poll with nothing to say.
type Answer = Arc<dyn Fn(&str) -> Option<Arc<Vec<u8>>> + Send + Sync>;

/// Starts a server that gives these answers and keeps its connections open, and returns its URL.
fn server(answer: Answer) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let answer = answer.clone();
            std::thread::spawn(move || drop(serve(stream, &answer)));
        }
    });
    url
}

fn serve(mut stream: TcpStream, answer: &Answer) -> std::io::Result<()> {
    stream.set_nodelay(true)?;
    let mut buf = vec![0u8; 1 << 18];
    loop {
        let (mut filled, mut head_end) = (0, None);
        while head_end.is_none() {
            let read = stream.read(&mut buf[filled..])?;
            if read == 0 {
                return Ok(());
            }
            filled += read;
            head_end = buf[..filled].windows(4).position(|w| w == b"\r\n\r\n").map(|at| at + 4);
        }
        let head_end = head_end.unwrap_or(filled);
        let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
        let length = head.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") { value.trim().parse::<usize>().ok() } else { None }
        });
        let mut left = length.unwrap_or(0).saturating_sub(filled - head_end);
        while left > 0 {
            let most = left.min(buf.len());
            left -= match stream.read(&mut buf[..most])? {
                0 => return Ok(()),
                read => read,
            };
        }
        let method = head.split_whitespace().nth(1).and_then(|path| path.rsplit('/').next()).unwrap_or_default();
        let Some(body) = answer(method) else {
            std::thread::sleep(Duration::from_secs(600));
            return Ok(());
        };
        let mut reply = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        reply.extend_from_slice(&body);
        stream.write_all(&reply)?;
    }
}

fn ok(result: Value) -> Arc<Vec<u8>> {
    Arc::new(json!({ "ok": true, "result": result }).to_string().into_bytes())
}

fn me() -> Arc<Vec<u8>> {
    ok(json!({ "id": 99, "is_bot": true, "first_name": "Bot", "username": "stub_bot" }))
}

/// A group message as Telegram sends one: formatted text, and for every fourth a reply to another message.
fn message(id: i64) -> Value {
    let date = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let chat = json!({ "id": GROUP, "type": "supergroup", "title": "A fairly ordinary group", "username": "ordinary" });
    let from = json!({
        "id": 777_000 + id % 50, "is_bot": false, "first_name": "Alice", "last_name": "Liddell", "username": "alice",
        "language_code": "en", "is_premium": true
    });
    let mut message = json!({
        "message_id": id, "from": from, "chat": chat, "date": date,
        "text": "Hello there, this is a fairly ordinary chat message, see https://example.com and @alice",
        "entities": [
            { "type": "bold", "offset": 0, "length": 5 },
            { "type": "url", "offset": 57, "length": 19 },
            { "type": "mention", "offset": 81, "length": 6 }
        ],
        "link_preview_options": { "url": "https://example.com" }
    });
    if id % 4 == 0 {
        message["reply_to_message"] = json!({
            "message_id": id - 1, "from": from, "chat": chat, "date": date, "text": "And this is what it replies to."
        });
    }
    message
}

/// The answers to `count` polls of [`BATCH`] messages each, with ids that go on from one to the next.
fn polls(count: usize) -> VecDeque<Arc<Vec<u8>>> {
    let update = |id: usize| json!({ "update_id": id, "message": message(id as i64) });
    (0..count).map(|n| ok((1..=BATCH).map(|i| update(n * BATCH + i)).collect())).collect()
}

fn client(rt: &Runtime, url: &str) -> Client {
    let start = Client::builder("bench", 1, "hash").bot_api(TOKEN).bot_api_url(url).catch_up(true).start();
    let client = rt.block_on(start).unwrap();
    client.on_message(filters::all(), |_| async { Ok::<_, Error>(()) });
    client
}

/// How long `run` takes from its first poll to the poll after the last batch, per update.
fn polled_updates(rt: &Runtime) {
    let mut left = polls(BATCHES);
    let (first, started) = mpsc::channel();
    let (last, ended) = mpsc::channel();
    let answer = Mutex::new(move |method: &str| {
        if method != "getUpdates" {
            return Some(me());
        }
        if left.len() == BATCHES {
            let _ = first.send(Instant::now());
        }
        let next = left.pop_front();
        if next.is_none() {
            let _ = last.send(Instant::now());
        }
        next
    });
    let url = server(Arc::new(move |method| {
        let mut answer = answer.lock().unwrap();
        answer(method)
    }));
    let client = client(rt, &url);
    let runner = client.clone();
    let run = rt.spawn(async move { runner.run().await });
    let taken = ended.recv().unwrap() - started.recv().unwrap();
    let per_update = taken.as_nanos() as f64 / (BATCH * BATCHES) as f64;
    println!("{:<28} {per_update:>12.1}", "poll loop, per update");
    client.stop();
    rt.block_on(run).unwrap().unwrap();
}

/// Calls that take several requests, to a server that answers each after [`AWAY`].
fn round_trips(rt: &Runtime) {
    let answer = |method: &str| {
        std::thread::sleep(AWAY);
        Some(match method {
            "getMe" => me(),
            "getChat" => ok(json!({ "id": 7, "type": "private", "first_name": "Ann" })),
            // The message has a caption, which only `editMessageCaption` takes.
            "editMessageText" => {
                let description = "Bad Request: there is no text in the message to edit";
                Arc::new(json!({ "ok": false, "error_code": 400, "description": description }).to_string().into_bytes())
            }
            _ => ok(message(1000)),
        })
    };
    let client = client(rt, &server(Arc::new(answer)));
    timing::bench("get_users x10, 5 ms away", || {
        rt.block_on(client.get_users(1..=10i64)).unwrap();
    });
    timing::bench("edit caption, 5 ms away", || {
        rt.block_on(client.edit_message_caption(7, 1000, "new").into_future()).unwrap();
    });
}

/// A document sent through the raw client.
#[derive(serde::Serialize)]
struct SendDocument {
    chat_id: i64,
    document: InputFile,
}

impl Request for SendDocument {
    const NAME: &'static str = "sendDocument";
    type Response = Value;
}

fn main() {
    timing::header();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let batch = polls(1).pop_front();
    let sent = ok(message(1000));
    let url = server(Arc::new(move |method| match method {
        "getUpdates" => batch.clone(),
        "getMe" => Some(me()),
        "getChat" => Some(ok(json!({ "id": GROUP, "type": "supergroup", "title": "A fairly ordinary group" }))),
        _ => Some(sent.clone()),
    }));

    let api = BotApi::builder(TOKEN).url(&url).build().unwrap();
    let request = GetUpdates { offset: Some(1), limit: None, timeout: None, allowed_updates: None };
    let document = InputFile::upload("a.bin", vec![0xab; UPLOAD]);
    let document = SendDocument { chat_id: GROUP, document };
    let client = client(&rt, &url);
    let bytes = vec![0xab; UPLOAD];
    let path = std::env::temp_dir().join("vaegram-bench-upload");
    std::fs::write(&path, &bytes).unwrap();

    for _ in 0..REPEATS {
        timing::bench("invoke getUpdates x100", || {
            assert_eq!(rt.block_on(api.invoke(&request)).unwrap().len(), BATCH);
        });
        timing::bench("client send_message", || {
            rt.block_on(client.send_message(GROUP, "Hello there").into_future()).unwrap();
        });
        timing::bench("invoke sendDocument 32M", || {
            rt.block_on(api.invoke(&document)).unwrap();
        });
        timing::bench("client send_document 32M", || {
            let upload = Upload::bytes("a.bin", &bytes);
            rt.block_on(client.send_document(GROUP, upload).into_future()).unwrap();
        });
        timing::bench("client send_document file 32M", || {
            rt.block_on(client.send_document(GROUP, &path).into_future()).unwrap();
        });
        polled_updates(&rt);
        round_trips(&rt);
    }
    std::fs::remove_file(&path).unwrap();

    let webhook = client.webhook(SECRET).unwrap();
    let runner = webhook.clone();
    let run = rt.spawn(async move { runner.run().await });
    let headers = [("X-Telegram-Bot-Api-Secret-Token", SECRET)];
    let mut id = 0i64;
    let mut deliver = || {
        id += 1;
        // Built here, so its cost is in every number, before and after alike.
        let body = json!({ "update_id": id, "message": message(id) }).to_string();
        rt.block_on(webhook.handle(body.as_bytes(), headers))
    };
    while deliver() != WebhookResponse::Accepted {
        std::thread::sleep(Duration::from_millis(1));
    }
    for _ in 0..REPEATS {
        timing::bench("webhook handle (+ building)", || {
            assert_eq!(deliver(), WebhookResponse::Accepted);
        });
        timing::bench("building alone", || {
            std::hint::black_box(json!({ "update_id": 1, "message": message(1) }).to_string());
        });
    }
    client.stop();
    rt.block_on(run).unwrap().unwrap();
}
