//! A local stand-in for the Bot API's HTTP server, for unit tests of the requests this module sends.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use super::{BotApi, Transport};
use crate::session::Events;

/// A server that answers each request with the next of its answers, and leaves the ones past the last open.
pub(crate) struct TestApi {
    pub(crate) url: String,
    calls: mpsc::UnboundedReceiver<(String, Value)>,
}

impl TestApi {
    /// Starts one that gives these `answers`, whole envelopes, in order.
    pub(crate) async fn start(answers: Vec<Value>) -> TestApi {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, calls) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut answers = answers.into_iter();
            let mut unanswered = Vec::new();
            while let Ok((mut stream, _)) = listener.accept().await {
                let Some(call) = request(&mut stream).await else { continue };
                let _ = tx.send(call);
                let Some(answer) = answers.next() else {
                    unanswered.push(stream);
                    continue;
                };
                let answer = answer.to_string();
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", answer.len());
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(answer.as_bytes()).await;
            }
        });
        TestApi { url, calls }
    }

    /// A bridge that talks to this server and takes no updates.
    pub(crate) fn transport(&self) -> Transport {
        let (updates, _) = mpsc::channel(1);
        let api = BotApi::builder("1:token").url(&self.url).build().unwrap();
        Transport::new(api, updates, Arc::new(Events::default()))
    }

    /// The next request the server got: its Bot API method and its body.
    pub(crate) async fn call(&mut self) -> (String, Value) {
        let call = tokio::time::timeout(Duration::from_secs(10), self.calls.recv()).await;
        call.expect("no request in time").expect("the server stopped")
    }
}

/// The envelope of a request that worked.
pub(crate) fn ok(result: Value) -> Value {
    json!({ "ok": true, "result": result })
}

/// Reads one request with a JSON body; `None` when the connection ends before it does.
async fn request(stream: &mut TcpStream) -> Option<(String, Value)> {
    let mut data: Vec<u8> = Vec::new();
    loop {
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&data[..end]);
            let length = head.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if name.eq_ignore_ascii_case("content-length") { value.trim().parse::<usize>().ok() } else { None }
            })?;
            if data.len() >= end + 4 + length {
                let method = head.split_whitespace().nth(1)?.rsplit('/').next()?.to_owned();
                return Some((method, serde_json::from_slice(&data[end + 4..]).ok()?));
            }
        }
        if stream.read_buf(&mut data).await.ok()? == 0 {
            return None;
        }
    }
}
