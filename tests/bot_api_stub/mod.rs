//! A local stand-in for the Bot API's HTTP server, for the offline Bot API tests that include it with
//! `mod bot_api_stub;`. It records every request, asks the test's [`Answer`] first, and falls back to
//! [`default_answer`] for the calls a client makes on its own (`getMe`, `getChat`, `getUpdates`) and for plain sends
//! and edits. No request leaves the machine and no real token is used.
#![allow(dead_code)] // each test binary uses a different part

use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use vaegram::Client;

pub const TOKEN: &str = "123:ABC";
/// The bot's own user id, as `getMe` answers it.
pub const BOT: i64 = 99;
/// What a download from `/file/bot<token>/<path>` returns.
pub const FILE_BYTES: &[u8] = b"file body";

/// A file part of a multipart request: its field, file name and bytes.
#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    pub field: String,
    pub filename: String,
    pub data: Vec<u8>,
}

/// One request the stub got: the Bot API method (`file` for a download, with the path in `body["path"]`), its
/// fields, and its file parts. A multipart request's fields are strings, as they went.
#[derive(Debug, Clone)]
pub struct Call {
    pub method: String,
    pub body: Value,
    pub files: Vec<Part>,
}

/// The test's answer to one request. `Some(Ok(result))` goes out as `{"ok": true, "result": …}`.
/// `Some(Err(envelope))` goes out whole, with the envelope's `error_code` as the HTTP status, as Telegram does: build
/// one with [`error`], or use `fixture("response-429.json")`. `None` leaves the request to [`default_answer`].
pub type Answer = Arc<dyn Fn(&Call) -> Option<Result<Value, Value>> + Send + Sync>;

struct State {
    polls: Mutex<VecDeque<Vec<Value>>>,
    answer: Answer,
    calls: mpsc::UnboundedSender<Call>,
    next_message_id: AtomicI64,
}

pub struct Stub {
    pub url: String,
    calls: mpsc::UnboundedReceiver<Call>,
}

impl Stub {
    /// A stub whose first `getUpdates` returns `updates`, with the default answers for everything.
    pub async fn start(updates: Vec<Value>) -> Stub {
        Stub::with(vec![updates], Arc::new(|_: &Call| -> Option<Result<Value, Value>> { None })).await
    }

    /// A stub whose `getUpdates` calls return the batches of `polls` in order, one batch per call; once they run
    /// out, each `getUpdates` waits 100 ms and returns `[]`. `answer` is asked first for every request.
    pub async fn with(polls: Vec<Vec<Value>>, answer: Answer) -> Stub {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, calls) = mpsc::unbounded_channel();
        let state = Arc::new(State {
            polls: Mutex::new(polls.into()),
            answer,
            calls: tx,
            next_message_id: AtomicI64::new(1000),
        });
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(stream, state.clone()));
            }
        });
        Stub { url, calls }
    }

    /// A started client in Bot API mode against this stub. `name` names its storage: use the test file's name.
    pub async fn client(&self, name: &str) -> Client {
        Client::builder(name, 1, "hash").bot_api(TOKEN).bot_api_url(&self.url).catch_up(true).start().await.unwrap()
    }

    /// The next request that `matches`, skipping the others. Panics after 10 s without one.
    pub async fn next_where(&mut self, matches: impl Fn(&Call) -> bool) -> Call {
        loop {
            let call = tokio::time::timeout(Duration::from_secs(10), self.calls.recv())
                .await
                .expect("no such request in time")
                .expect("the stub stopped");
            if matches(&call) {
                return call;
            }
        }
    }

    /// The next request a friendly method or handler made, past the ones the client makes on its own: `getMe`,
    /// `getChat` and `getUpdates`.
    pub async fn next(&mut self) -> Call {
        self.next_where(|call| !is_background(call)).await
    }

    /// The one request a handler made: waits for it as [`Stub::next`] does, then panics if another follows.
    pub async fn only(&mut self) -> Call {
        let call = self.next().await;
        let extra = self.calls_within(Duration::from_millis(300)).await;
        assert!(extra.is_empty(), "more than one request went out: {call:?}, then {extra:?}");
        call
    }

    /// Every request past `getMe`, `getChat` and `getUpdates` that arrives within `window`. Use it to check that
    /// nothing is sent; a request that must arrive can take longer on a slow machine, so wait for it with
    /// [`Stub::next`] or [`Stub::only`].
    pub async fn calls_within(&mut self, window: Duration) -> Vec<Call> {
        let deadline = tokio::time::Instant::now() + window;
        let mut calls = Vec::new();
        while let Ok(Some(call)) = tokio::time::timeout_at(deadline, self.calls.recv()).await {
            if !is_background(&call) {
                calls.push(call);
            }
        }
        calls
    }
}

fn is_background(call: &Call) -> bool {
    matches!(call.method.as_str(), "getMe" | "getChat" | "getUpdates")
}

/// Runs `client`'s dispatcher in the background. Stop it with `client.stop()`, then [`stopped`].
pub fn run(client: &Client) -> JoinHandle<vaegram::Result<()>> {
    let runner = client.clone();
    tokio::spawn(async move { runner.run().await })
}

/// Waits up to 10 s for a dispatcher [`run`] started to stop, and returns what `run` returned.
pub async fn stopped(run: JoinHandle<vaegram::Result<()>>) -> vaegram::Result<()> {
    tokio::time::timeout(Duration::from_secs(10), run).await.expect("run didn't stop").unwrap()
}

/// A Telegram error envelope: `{"ok": false, "error_code": code, "description": description}`.
pub fn error(code: i64, description: &str) -> Value {
    json!({ "ok": false, "error_code": code, "description": description })
}

/// A sample from `tests/data/botapi_fixtures/`, parsed. All ids, names and tokens in them are made up.
pub fn fixture(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/botapi_fixtures").join(name);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

pub fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

/// A chat as `getChat` describes it: private for a positive id, a basic group above `-10^12`, else a supergroup.
pub fn chat(id: i64) -> Value {
    if id > 0 {
        json!({ "id": id, "type": "private", "first_name": "Ann" })
    } else if id > -1_000_000_000_000 {
        json!({ "id": id, "type": "group", "title": "Group" })
    } else {
        json!({ "id": id, "type": "supergroup", "title": "Supergroup" })
    }
}

/// A number field of a request: a JSON number, or a string holding one (multipart fields are strings).
pub fn number(value: &Value) -> i64 {
    value.as_i64().or_else(|| value.as_str()?.parse().ok()).unwrap_or(0)
}

/// The bot's message `id` in the request's chat, as the Bot API returns it after a send or an edit, carrying the
/// request's `text` or `caption`.
pub fn message(id: i64, body: &Value) -> Value {
    let mut message = json!({
        "message_id": id,
        "date": unix_now(),
        "chat": chat(number(&body["chat_id"])),
        "from": { "id": BOT, "is_bot": true, "first_name": "Bot", "username": "stub_bot" },
    });
    for field in ["text", "caption"] {
        if let Some(value) = body.get(field) {
            message[field] = value.clone();
        }
    }
    message
}

/// The answers a test doesn't give itself: `getMe`, `getChat`, sends (a new message id from 1000 up), edits (the
/// same message id), `copyMessage`, `getFile`, and `true` for anything else.
fn default_answer(call: &Call, state: &State) -> Value {
    let body = &call.body;
    match call.method.as_str() {
        "getMe" => json!({ "id": BOT, "is_bot": true, "first_name": "Bot", "username": "stub_bot" }),
        "getChat" => chat(number(&body["chat_id"])),
        "copyMessage" => json!({ "message_id": state.next_message_id.fetch_add(1, Ordering::Relaxed) }),
        "getFile" => json!({
            "file_id": body["file_id"], "file_unique_id": "u", "file_size": FILE_BYTES.len(), "file_path": "files/f.bin"
        }),
        m if m.starts_with("send") && m != "sendChatAction" && m != "sendMediaGroup" => {
            message(state.next_message_id.fetch_add(1, Ordering::Relaxed), body)
        }
        m if m.starts_with("edit") && body.get("inline_message_id").is_none() => {
            message(number(&body["message_id"]), body)
        }
        _ => json!(true),
    }
}

async fn serve(mut stream: TcpStream, state: Arc<State>) {
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    let head_end = loop {
        if let Some(i) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        match stream.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => data.extend_from_slice(&buf[..n]),
        }
    };
    let head = String::from_utf8_lossy(&data[..head_end]).into_owned();
    let header = |wanted: &str| {
        head.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case(wanted).then(|| value.trim().to_owned())
        })
    };
    let length = header("content-length").and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
    let content_type = header("content-type").unwrap_or_default();
    while data.len() < head_end + length {
        match stream.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => data.extend_from_slice(&buf[..n]),
        }
    }
    let path = head.split_whitespace().nth(1).unwrap_or_default().to_owned();

    if let Some(file) = path.strip_prefix(&format!("/file/bot{TOKEN}/")) {
        let _ = state.calls.send(Call { method: "file".into(), body: json!({ "path": file }), files: Vec::new() });
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", FILE_BYTES.len());
        let _ = stream.write_all(head.as_bytes()).await;
        let _ = stream.write_all(FILE_BYTES).await;
        let _ = stream.shutdown().await;
        return;
    }

    let prefix = format!("/bot{TOKEN}/");
    assert!(path.starts_with(&prefix), "request to {path}");
    let method = path[prefix.len()..].to_owned();
    let raw = &data[head_end..head_end + length];
    let (body, files) = match content_type.split_once("boundary=") {
        Some((_, boundary)) => multipart(raw, boundary),
        None if length == 0 => (json!({}), Vec::new()),
        None => (serde_json::from_slice(raw).unwrap(), Vec::new()),
    };
    let call = Call { method, body, files };
    let _ = state.calls.send(call.clone());

    let answered = (state.answer)(&call);
    let (status, reply) = match answered {
        Some(Ok(result)) => (200, json!({ "ok": true, "result": result })),
        Some(Err(envelope)) => (envelope["error_code"].as_i64().unwrap_or(400), envelope),
        None if call.method == "getUpdates" => {
            let batch = state.polls.lock().unwrap().pop_front();
            let updates = match batch {
                Some(updates) => Value::Array(updates),
                None => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    json!([])
                }
            };
            (200, json!({ "ok": true, "result": updates }))
        }
        None => (200, json!({ "ok": true, "result": default_answer(&call, &state) })),
    };
    let reply = reply.to_string();
    let response = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        if status == 200 { "OK" } else { "Error" },
        reply.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// The text fields of a `multipart/form-data` body as a JSON object of strings, and its file parts.
fn multipart(body: &[u8], boundary: &str) -> (Value, Vec<Part>) {
    let delimiter = format!("--{}", boundary.trim_matches('"'));
    let mut fields = serde_json::Map::new();
    let mut files = Vec::new();
    for part in split(body, delimiter.as_bytes()).into_iter().skip(1) {
        // The last delimiter ends with `--`.
        if part.starts_with(b"--") {
            break;
        }
        let part = part.strip_prefix(b"\r\n").unwrap_or(part);
        let part = part.strip_suffix(b"\r\n").unwrap_or(part);
        let end = part.windows(4).position(|w| w == b"\r\n\r\n").expect("a part without headers");
        let head = String::from_utf8_lossy(&part[..end]).into_owned();
        let content = &part[end + 4..];
        let name = parameter(&head, "name").expect("a part without a name");
        match parameter(&head, "filename") {
            Some(filename) => files.push(Part { field: name, filename, data: content.to_vec() }),
            None => {
                fields.insert(name, Value::String(String::from_utf8_lossy(content).into_owned()));
            }
        }
    }
    (Value::Object(fields), files)
}

fn split<'a>(data: &'a [u8], separator: &[u8]) -> Vec<&'a [u8]> {
    let mut parts = Vec::new();
    let mut rest = data;
    while let Some(i) = rest.windows(separator.len()).position(|w| w == separator) {
        parts.push(&rest[..i]);
        rest = &rest[i + separator.len()..];
    }
    parts.push(rest);
    parts
}

/// `key="value"` of a part's `Content-Disposition`.
fn parameter(head: &str, key: &str) -> Option<String> {
    let marker = format!("; {key}=\"");
    let start = head.find(&marker)? + marker.len();
    let end = head[start..].find('"')? + start;
    Some(head[start..end].to_owned())
}
