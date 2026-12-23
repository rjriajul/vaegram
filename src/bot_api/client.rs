use std::fmt;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use http_body::{Frame, SizeHint};
use reqwest::StatusCode;
use reqwest::multipart::{Form, Part};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, ReadBuf};
use tokio::sync::Notify;

use super::Request;
use super::input_file::{self, Attachment, Bytes, Contents};
use super::polling::Polled;
use super::raw::types as bot;
use crate::errors::{Error, Result, RpcError};

const DEFAULT_URL: &str = "https://api.telegram.org";
// How long a request may take, beyond the wait a `getUpdates` long poll asks Telegram for.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(75);
// The most a connection may take to open, whatever the request timeout.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// A bot that talks to Telegram through the Bot API over HTTPS, instead of an MTProto session.
///
/// Cloning is cheap and every clone shares one connection pool.
#[derive(Clone)]
pub struct BotApi(Arc<Inner>);

struct Inner {
    http: reqwest::Client,
    // `<url>/bot<token>`: the token is in every request URL, so URLs are never printed.
    base: String,
    files: String,
    // The whole of a JSON request, or the longest wait for a byte of a file.
    timeout: Duration,
}

/// Builder for [`BotApi`], made by [`BotApi::builder`].
#[must_use]
pub struct BotApiBuilder {
    token: String,
    url: String,
    timeout: Duration,
}

// The URLs hold the token, so none of them is printed, or anything built from them.
impl fmt::Debug for BotApi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BotApi").finish_non_exhaustive()
    }
}

impl fmt::Debug for BotApiBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BotApiBuilder")
            .field("token", &"<redacted>")
            .field("url", &self.url)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl BotApi {
    /// A bot with this token from @BotFather, on `api.telegram.org`.
    pub fn new(token: impl Into<String>) -> Result<BotApi> {
        BotApi::builder(token).build()
    }

    /// A builder to set the server URL or the request timeout before connecting.
    pub fn builder(token: impl Into<String>) -> BotApiBuilder {
        BotApiBuilder { token: token.into(), url: DEFAULT_URL.into(), timeout: DEFAULT_TIMEOUT }
    }

    /// Sends one Bot API method and returns its `result`.
    ///
    /// A request holding an [`InputFile::Upload`](super::InputFile::Upload) goes as `multipart/form-data`,
    /// others as JSON. Telegram's errors come back as [`Error::Rpc`]; a `retry_after` becomes `420 FLOOD_WAIT_<n>`,
    /// so [`Error::flood_wait`] works as for MTProto, and a `migrate_to_chat_id` becomes
    /// [`Error::ChatMigrated`]. Common errors get their MTProto name, so `message is not modified` is
    /// `MESSAGE_NOT_MODIFIED` and [`Error::is_message_not_modified`] works too; any other is named after its
    /// description, as `CHAT_NOT_FOUND` for `chat not found`. A JSON request may take the builder's
    /// [`timeout`](BotApiBuilder::timeout) in all; an upload isn't bounded as a whole, as a big file on a slow link
    /// takes as long as it takes, but each piece of it may take the timeout at most to go, and so may the answer
    /// after the last.
    pub async fn invoke<R: Request>(&self, request: &R) -> Result<R::Response> {
        let (json, uploads) = input_file::collect(request).map_err(invalid)?;
        self.call_with_files(R::NAME, &json, &uploads).await
    }

    /// Sends `method` with a JSON body built by hand and returns its `result`, read as `T`: a type that names only
    /// the fields the bridge needs, or a [`Value`] for the result as it came.
    pub(crate) async fn call<T: DeserializeOwned>(&self, method: &str, body: &Value) -> Result<T> {
        let (status, answer) = receive(self.json(method, body)?.timeout(self.0.timeout)).await?;
        read(status, &answer)
    }

    /// `getUpdates`, which Telegram holds open up to `hold` before it answers: it may take that much longer than the
    /// builder's timeout.
    pub(crate) async fn get_updates(&self, body: &Value, hold: Duration) -> Result<Vec<Polled>> {
        let timeout = self.0.timeout.saturating_add(hold);
        let (status, answer) = receive(self.json("getUpdates", body)?.timeout(timeout)).await?;
        if let Ok(updates) = read::<Vec<bot::Update>>(status, &answer) {
            return Ok(updates.into_iter().map(|update| Polled::Update(Box::new(update))).collect());
        }
        // One update that can't be read fails the whole answer, so they are read one by one; an error fails again.
        Ok(read::<Vec<Value>>(status, &answer)?.into_iter().map(Polled::read).collect())
    }

    fn json(&self, method: &str, body: &Value) -> Result<reqwest::RequestBuilder> {
        let url = format!("{}/{method}", self.0.base);
        let body = serde_json::to_vec(body).map_err(invalid)?;
        Ok(self.0.http.post(url).header(reqwest::header::CONTENT_TYPE, "application/json").body(body))
    }

    /// [`call`](Self::call) with files: with any upload the body goes as `multipart/form-data`, every upload as a
    /// part, else as JSON. `body` names each upload by an [`input_file::marker`].
    pub(crate) async fn call_with_files<T: DeserializeOwned>(
        &self,
        method: &str,
        body: &Value,
        uploads: &[Attachment],
    ) -> Result<T> {
        if uploads.is_empty() {
            return self.call(method, body).await;
        }
        let url = format!("{}/{method}", self.0.base);
        let progress = Arc::new(Notify::new());
        let request = self.0.http.post(url).multipart(form(body, uploads, &progress).await?);
        let (status, answer) = watched(receive(request), &progress, self.0.timeout).await?;
        read(status, &answer)
    }

    /// Starts downloading the file `getFile` named by `file_path`; its bytes are read as they arrive. No byte may
    /// take longer than the builder's timeout to come, the answer's head included, but the whole file may. A path
    /// from the root, which a local Bot API server in `--local` mode returns, is the file on that server's disk: it
    /// is read from there, so the client must run where it can see that disk.
    pub(crate) async fn fetch(&self, file_path: &str) -> Result<FileBody> {
        if Path::new(file_path).has_root() {
            let file = tokio::fs::File::open(file_path).await.map_err(Error::Io)?;
            return Ok(FileBody { source: Source::Disk(file), timeout: self.0.timeout });
        }
        let request = self.0.http.get(self.file_url(file_path)).send();
        let response = tokio::time::timeout(self.0.timeout, request).await.map_err(|_| Error::Timeout)?;
        let response = response.map_err(network)?;
        let status = response.status();
        if !status.is_success() {
            return Err(Error::Io(std::io::Error::other(format!("the Bot API file server answered {status}"))));
        }
        Ok(FileBody { source: Source::Http(response), timeout: self.0.timeout })
    }

    /// The URL to download a file from, given the `file_path` that `getFile` returned. It holds the bot's token, so
    /// it must not be shown to anyone. A local Bot API server in `--local` mode serves no files: its `file_path` is
    /// the file's path on its disk, to read from there, and this URL leads nowhere.
    pub fn file_url(&self, file_path: &str) -> String {
        format!("{}/{file_path}", self.0.files)
    }
}

impl BotApiBuilder {
    /// The Bot API server, `https://api.telegram.org` unless set; a local Bot API server's URL goes here. A server
    /// in `--local` mode hands files over as paths on its disk, which downloads read, so the client must see that
    /// disk.
    pub fn url(mut self, url: impl Into<String>) -> Self {
        self.url = url.into();
        self
    }

    /// How long one JSON request may take, 75 seconds unless set. The client's own `getUpdates` long poll may take
    /// this long beyond the 50 seconds it asks Telegram to wait; a `getUpdates` sent through
    /// [`invoke`](BotApi::invoke) has no such allowance, so its `timeout` must be shorter than this. A file download
    /// may take as long as it needs, but waits this long at most for each piece of it.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Builds the client. Nothing is sent yet.
    pub fn build(self) -> Result<BotApi> {
        let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|e| Error::Io(std::io::Error::other(e)))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        // No timeout for whole requests here: JSON requests set their own, and file transfers have none.
        let connect = self.timeout.min(CONNECT_TIMEOUT);
        let http = reqwest::Client::builder().tls_backend_preconfigured(tls).connect_timeout(connect);
        let http = http.build().map_err(network)?;
        let url = self.url.trim_end_matches('/');
        let base = format!("{url}/bot{}", self.token);
        let files = format!("{url}/file/bot{}", self.token);
        Ok(BotApi(Arc::new(Inner { http, base, files, timeout: self.timeout })))
    }
}

/// A file being downloaded from the Bot API's file server, or read from the disk of a local one.
pub(crate) struct FileBody {
    source: Source,
    // The longest wait for the next piece.
    timeout: Duration,
}

enum Source {
    Http(reqwest::Response),
    Disk(tokio::fs::File),
}

/// The most read from disk at a time.
const DISK_PIECE: usize = 64 * 1024;

impl FileBody {
    /// Appends the next piece of the file to `buf`; `false`, with nothing appended, once the file has ended.
    pub(crate) async fn read_into(&mut self, buf: &mut Vec<u8>) -> Result<bool> {
        let response = match &mut self.source {
            Source::Http(response) => response,
            Source::Disk(file) => {
                buf.reserve(DISK_PIECE);
                return Ok(file.read_buf(buf).await.map_err(Error::Io)? > 0);
            }
        };
        let piece = tokio::time::timeout(self.timeout, response.chunk()).await.map_err(|_| Error::Timeout)?;
        match piece.map_err(network)? {
            Some(piece) => {
                buf.extend_from_slice(&piece);
                Ok(true)
            }
            None => Ok(false),
        }
    }
}

/// The multipart body: an upload's bytes are shared with its part, not copied, and each piece of them reqwest takes
/// to send marks `progress`. A file is opened here, so one that is gone fails before anything is sent.
async fn form(json: &Value, uploads: &[Attachment], progress: &Arc<Notify>) -> Result<Form> {
    let mut form = Form::new();
    for field in form_fields(json.clone(), uploads.to_vec()) {
        form = match field {
            Field::Text(key, text) => form.text(key, text),
            Field::File(key, name, contents) => {
                let (left, source) = match contents {
                    Contents::Memory(data) => (data.len() as u64, UploadSource::Memory(data)),
                    Contents::File(path) => open(&path).await?,
                };
                let upload = Upload { source, left, progress: progress.clone() };
                form.part(key, Part::stream_with_length(reqwest::Body::wrap(upload), left).file_name(name))
            }
        };
    }
    Ok(form)
}

/// The file at `path` as it is now, with its length. Some files hold less than the size they report, such as those
/// under Linux's `/sys`, or report none: one without a byte at its reported end is read whole to learn its length.
async fn open(path: &Path) -> io::Result<(u64, UploadSource)> {
    let mut file = tokio::fs::File::open(path).await?;
    let size = file.metadata().await?.len();
    if size > 0 {
        file.seek(io::SeekFrom::Start(size - 1)).await?;
        let full = file.read(&mut [0u8]).await? == 1;
        file.rewind().await?;
        if full {
            return Ok((size, UploadSource::File(file, Vec::new())));
        }
    }
    let mut data = Vec::new();
    file.read_to_end(&mut data).await?;
    Ok((data.len() as u64, UploadSource::Memory(data.into())))
}

/// The most of an upload handed to reqwest at a time: it takes the next piece once the last is on its way.
const PIECE: usize = 64 * 1024;

/// An upload as a body reqwest takes a piece at a time, so a stalled link, which takes no more, can be told from a
/// slow one.
struct Upload {
    source: UploadSource,
    // The bytes still to go: a file that grows meanwhile is sent up to the length the request announced.
    left: u64,
    progress: Arc<Notify>,
}

enum UploadSource {
    Memory(Bytes),
    /// An open file and the buffer its next piece is read into.
    File(tokio::fs::File, Vec<u8>),
}

impl http_body::Body for Upload {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<io::Result<Frame<Bytes>>>> {
        if self.left == 0 {
            return Poll::Ready(None);
        }
        let most = self.left.min(PIECE as u64) as usize;
        let piece = match &mut self.source {
            UploadSource::Memory(data) => data.split_to(most),
            UploadSource::File(file, buf) => {
                buf.resize(most, 0);
                let mut into = ReadBuf::new(buf);
                ready!(Pin::new(file).poll_read(cx, &mut into))?;
                let read = into.filled().len();
                if read == 0 {
                    let cut = "the file got shorter while it was sent";
                    return Poll::Ready(Some(Err(io::Error::new(io::ErrorKind::UnexpectedEof, cut))));
                }
                buf.truncate(read);
                std::mem::take(buf).into()
            }
        };
        self.left -= piece.len() as u64;
        self.progress.notify_one();
        Poll::Ready(Some(Ok(Frame::data(piece))))
    }

    fn is_end_stream(&self) -> bool {
        self.left == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.left)
    }
}

/// `answer`, ended with [`Error::Timeout`] once `idle` passes with no piece of an upload taken: before the first,
/// between two, or after the last while the answer doesn't come.
async fn watched<T>(answer: impl Future<Output = Result<T>>, progress: &Notify, idle: Duration) -> Result<T> {
    tokio::pin!(answer);
    loop {
        tokio::select! {
            result = &mut answer => return result,
            moved = tokio::time::timeout(idle, progress.notified()) => {
                if moved.is_err() {
                    return Err(Error::Timeout);
                }
            }
        }
    }
}

#[derive(Debug, PartialEq)]
enum Field {
    Text(String, String),
    File(String, String, Contents),
}

/// The fields of a multipart body: a top-level field that is an upload's [`input_file::marker`] carries the upload
/// itself, a marker deeper in (inside `media` JSON) becomes `attach://<key>` with the upload a part under that key,
/// and every other field is text, whatever it says.
fn form_fields(json: Value, uploads: Vec<Attachment>) -> Vec<Field> {
    let mut uploads: Vec<Option<Attachment>> = uploads.into_iter().map(Some).collect();
    let mut fields = Vec::new();
    let Value::Object(object) = json else { return fields };
    for (key, mut value) in object {
        let marked = input_file::marked(&value);
        let own = marked.and_then(|k| uploads.iter_mut().find(|u| u.as_ref().is_some_and(|u| u.0 == k)));
        if let Some((_, name, data)) = own.and_then(Option::take) {
            fields.push(Field::File(key, name, data));
            continue;
        }
        input_file::attach(&mut value);
        let text = match value {
            Value::Null => continue,
            Value::String(s) => s,
            other => other.to_string(),
        };
        fields.push(Field::Text(key, text));
    }
    fields.extend(uploads.into_iter().flatten().map(|(key, name, data)| Field::File(key, name, data)));
    fields
}

#[derive(Deserialize)]
struct Envelope<T> {
    ok: bool,
    result: Option<T>,
    error_code: Option<i32>,
    description: Option<String>,
    parameters: Option<Parameters>,
}

#[derive(Deserialize)]
struct Parameters {
    retry_after: Option<u32>,
    migrate_to_chat_id: Option<i64>,
}

impl<T: DeserializeOwned> Envelope<T> {
    fn into_result(self) -> Result<T> {
        if self.ok {
            // A `null` result, or none, is still one for a `T` that takes it.
            return self.result.map_or_else(|| serde_json::from_value(Value::Null).map_err(invalid), Ok);
        }
        let code = self.error_code.unwrap_or(0);
        match self.parameters {
            Some(Parameters { retry_after: Some(seconds), .. }) => {
                return Err(Error::Rpc(RpcError::new(420, "FLOOD_WAIT", Some(seconds))));
            }
            Some(Parameters { migrate_to_chat_id: Some(chat_id), .. }) => {
                return Err(Error::ChatMigrated { chat_id });
            }
            _ => {}
        }
        Err(Error::Rpc(RpcError::new(code, error_name(self.description.as_deref().unwrap_or("")), None)))
    }
}

/// The MTProto name of a common error, else its description in the same form: `Bad Request: chat not found` ->
/// `CHAT_NOT_FOUND`.
fn error_name(description: &str) -> String {
    let text = description.split_once(": ").map_or(description, |(_, rest)| rest);
    if let Some(name) = mtproto_name(text) {
        return name.to_owned();
    }
    let mut name: String =
        text.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect();
    while name.contains("__") {
        name = name.replace("__", "_");
    }
    name.trim_matches('_').to_owned()
}

/// The MTProto name of the error `text` describes, for the errors [`Error`]'s `is_*` helpers name. The texts are the
/// ones in the source of Telegram's Bot API server, which words these names itself or finds the problem before asking
/// Telegram.
fn mtproto_name(text: &str) -> Option<&'static str> {
    Some(match text {
        _ if text.starts_with("message is not modified") => "MESSAGE_NOT_MODIFIED",
        "bot was blocked by the user" => "USER_IS_BLOCKED",
        "query is too old and response timeout expired or query ID is invalid" => "QUERY_ID_INVALID",
        "message to edit not found"
        | "message to delete not found"
        | "message to forward not found"
        | "message to copy not found"
        | "message to react not found"
        | "message to pin not found"
        | "message to unpin not found" => "MESSAGE_ID_INVALID",
        "have no write access to the chat" => "CHAT_WRITE_FORBIDDEN",
        "need administrator rights in the channel chat" => "CHAT_ADMIN_REQUIRED",
        "bot was kicked from the supergroup chat" | "bot was kicked from the channel chat" => "CHANNEL_PRIVATE",
        _ => return None,
    })
}

/// Sends `request` and takes in the whole answer.
async fn receive(request: reqwest::RequestBuilder) -> Result<(StatusCode, Bytes)> {
    let response = request.send().await.map_err(network)?;
    let status = response.status();
    Ok((status, response.bytes().await.map_err(network)?))
}

/// The result in the envelope Telegram answered with.
fn read<T: DeserializeOwned>(status: StatusCode, answer: &[u8]) -> Result<T> {
    match serde_json::from_slice::<Envelope<T>>(answer) {
        Ok(envelope) => envelope.into_result(),
        // Not Telegram's envelope but the error page of a proxy in front of it: its status says what is wrong.
        Err(_) if !status.is_success() => {
            let text = format!("the Bot API server answered {status}");
            Err(Error::Io(io::Error::new(io::ErrorKind::InvalidData, text)))
        }
        Err(e) => Err(invalid(e)),
    }
}

pub(super) fn invalid(e: serde_json::Error) -> Error {
    Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

// `without_url` keeps the token, which is in every request URL, out of the error.
fn network(e: reqwest::Error) -> Error {
    if e.is_timeout() { Error::Timeout } else { Error::Io(std::io::Error::other(e.without_url())) }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::{BotApi, Envelope, Field, error_name, form_fields};
    use crate::bot_api::input_file::{Contents, marker};
    use crate::errors::Error;

    fn envelope<T: serde::de::DeserializeOwned>(json: &str) -> Envelope<T> {
        serde_json::from_str(json).unwrap()
    }

    fn memory(data: &[u8]) -> Contents {
        Contents::Memory(data.to_vec().into())
    }

    #[test]
    fn answers_become_results_or_rpc_errors() {
        let ok: i64 = envelope(r#"{"ok":true,"result":42}"#).into_result().unwrap();
        assert_eq!(ok, 42);

        let flood = envelope(
            r#"{"ok":false,"error_code":429,"description":"Too Many Requests: retry after 7","parameters":{"retry_after":7}}"#,
        );
        let Err(Error::Rpc(e)) = Envelope::<bool>::into_result(flood) else { panic!("expected an rpc error") };
        assert_eq!(e.flood_wait(), Some(std::time::Duration::from_secs(7)));

        let missing = envelope(r#"{"ok":false,"error_code":400,"description":"Bad Request: chat not found"}"#);
        let Err(Error::Rpc(e)) = Envelope::<bool>::into_result(missing) else { panic!("expected an rpc error") };
        assert_eq!((e.code, e.name.as_str()), (400, "CHAT_NOT_FOUND"));
    }

    #[test]
    fn a_migrated_group_names_its_supergroup() {
        let moved = envelope(
            r#"{"ok":false,"error_code":400,"description":"Bad Request: group chat was upgraded to a supergroup chat","parameters":{"migrate_to_chat_id":-1001}}"#,
        );
        let error = Envelope::<bool>::into_result(moved).unwrap_err();
        assert!(matches!(error, Error::ChatMigrated { chat_id: -1001 }), "{error}");
        assert!(error.to_string().contains("-1001"), "{error}");
    }

    #[test]
    fn error_names_read_like_mtproto() {
        assert_eq!(error_name("Bad Request: PEER_ID_INVALID"), "PEER_ID_INVALID");
        assert_eq!(error_name("Unauthorized"), "UNAUTHORIZED");
        // No MTProto name says the same, so these are named after their text.
        assert_eq!(error_name("Bad Request: message to be replied not found"), "MESSAGE_TO_BE_REPLIED_NOT_FOUND");
        assert_eq!(
            error_name("Forbidden: bot is not a member of the channel chat"),
            "BOT_IS_NOT_A_MEMBER_OF_THE_CHANNEL_CHAT"
        );
    }

    #[test]
    fn common_errors_get_the_name_their_helper_checks() {
        let unchanged = envelope(
            r#"{"ok":false,"error_code":400,"description":"Bad Request: message is not modified: specified new message content and reply markup are exactly the same as a current content and reply markup of the message"}"#,
        );
        let error = Envelope::<bool>::into_result(unchanged).unwrap_err();
        assert!(error.is_message_not_modified(), "{error}");

        let named = [
            ("Forbidden: bot was blocked by the user", "USER_IS_BLOCKED"),
            ("Bad Request: query is too old and response timeout expired or query ID is invalid", "QUERY_ID_INVALID"),
            ("Bad Request: message to edit not found", "MESSAGE_ID_INVALID"),
            ("Bad Request: message to delete not found", "MESSAGE_ID_INVALID"),
            ("Bad Request: have no write access to the chat", "CHAT_WRITE_FORBIDDEN"),
            ("Bad Request: need administrator rights in the channel chat", "CHAT_ADMIN_REQUIRED"),
            ("Forbidden: bot was kicked from the supergroup chat", "CHANNEL_PRIVATE"),
        ];
        for (description, name) in named {
            assert_eq!(error_name(description), name, "{description}");
        }
    }

    #[test]
    fn top_level_uploads_are_parts_and_nested_ones_go_by_key() {
        let file = |key: &str, name: &str| (key.to_owned(), name.to_owned(), memory(b"x"));
        let uploads = vec![file("file0", "a.txt"), file("file1", "b.jpg")];
        let json = json!({
            "chat_id": 5,
            "document": marker("file0"),
            "media": [{ "type": "photo", "media": marker("file1") }],
            "thumbnail": null,
        });
        // serde_json keeps keys sorted or in insertion order depending on its features; both give this order.
        let media = json!([{ "type": "photo", "media": "attach://file1" }]).to_string();
        assert_eq!(
            form_fields(json, uploads),
            [
                Field::Text("chat_id".into(), "5".into()),
                Field::File("document".into(), "a.txt".into(), memory(b"x")),
                Field::Text("media".into(), media),
                Field::File("file1".into(), "b.jpg".into(), memory(b"x")),
            ]
        );
    }

    #[test]
    fn text_that_reads_like_an_attachment_stays_text() {
        let uploads = vec![("file0".to_owned(), "a.jpg".to_owned(), memory(b"x"))];
        let json = json!({ "caption": "attach://file0", "photo": marker("file0") });
        assert_eq!(
            form_fields(json, uploads),
            [
                Field::Text("caption".into(), "attach://file0".into()),
                Field::File("photo".into(), "a.jpg".into(), memory(b"x")),
            ]
        );
    }

    /// A server that takes one request and answers with `pieces` of a body, each after `gap`, the head at once.
    async fn slow_server(pieces: Vec<&'static [u8]>, gap: Duration) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = stream.read(&mut [0u8; 4096]).await;
            let length: usize = pieces.iter().map(|p| p.len()).sum();
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n");
            let _ = stream.write_all(head.as_bytes()).await;
            for piece in pieces {
                tokio::time::sleep(gap).await;
                let _ = stream.write_all(piece).await;
            }
        });
        url
    }

    fn api(url: &str, timeout: Duration) -> BotApi {
        BotApi::builder("1:x").url(url).timeout(timeout).build().unwrap()
    }

    #[tokio::test]
    async fn a_json_request_is_bounded_as_a_whole() {
        let url = slow_server(vec![&br#"{"ok":true,"result":true}"#[..]], Duration::from_millis(500)).await;
        let error = api(&url, Duration::from_millis(150)).call::<bool>("getMe", &json!({})).await.unwrap_err();
        assert!(matches!(error, Error::Timeout), "{error:?}");
    }

    #[test]
    fn a_proxy_s_error_page_is_reported_by_its_status() {
        let page = b"<html><head><title>502 Bad Gateway</title></head></html>";
        let error = super::read::<bool>(reqwest::StatusCode::BAD_GATEWAY, page).unwrap_err();
        assert!(matches!(error, Error::Io(_)), "{error:?}");
        assert!(error.to_string().contains("502 Bad Gateway"), "{error}");
        // An envelope says more than the status it came with.
        let refused = br#"{"ok":false,"error_code":403,"description":"Forbidden: bot was blocked by the user"}"#;
        let error = super::read::<bool>(reqwest::StatusCode::FORBIDDEN, refused).unwrap_err();
        assert!(error.is_user_is_blocked(), "{error}");
    }

    // The margins are wide on purpose: on a loaded 4-CPU machine the head alone once took over 300 ms to come.
    #[tokio::test]
    async fn a_file_may_take_longer_than_the_timeout_but_not_stall() {
        let pieces = vec![&b"abcde"[..]; 5];
        let url = slow_server(pieces, Duration::from_millis(300)).await;
        let mut file = api(&url, Duration::from_secs(1)).fetch("f").await.unwrap();
        let mut got = Vec::new();
        while file.read_into(&mut got).await.unwrap() {}
        // 1.5 s in all, past the 1 s a JSON request may take.
        assert_eq!(got, b"abcde".repeat(5));

        let url = slow_server(vec![&b"ab"[..], &b"cd"[..]], Duration::from_secs(3)).await;
        let mut file = api(&url, Duration::from_secs(1)).fetch("f").await.unwrap();
        let error = file.read_into(&mut Vec::new()).await.unwrap_err();
        assert!(matches!(error, Error::Timeout), "{error:?}");
    }

    #[tokio::test]
    async fn a_local_server_s_file_is_read_from_its_disk() {
        // `--local` mode answers getFile with the file's absolute path; the server has no file endpoint to ask.
        let path = std::env::temp_dir().join(format!("vaegram-local-file-{}", std::process::id()));
        let data: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        std::fs::write(&path, &data).unwrap();
        let api = api("http://127.0.0.1:9", Duration::from_secs(1));
        let mut file = api.fetch(path.to_str().unwrap()).await.unwrap();
        let mut got = Vec::new();
        while file.read_into(&mut got).await.unwrap() {}
        drop(file);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(got, data);
    }

    /// A server that takes one request whole and hands it on, then answers `true`, or with `answer` off keeps the
    /// connection open without a word until the client leaves.
    async fn receiving_server(answer: bool) -> (String, tokio::sync::oneshot::Receiver<Vec<u8>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (mut data, mut buf) = (Vec::new(), vec![0u8; 1 << 16]);
            loop {
                if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
                    let length = head.lines().find_map(|line| line.strip_prefix("content-length:"));
                    if length.and_then(|n| n.trim().parse::<usize>().ok()).is_some_and(|n| data.len() >= end + 4 + n) {
                        break;
                    }
                }
                match stream.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => data.extend_from_slice(&buf[..n]),
                }
            }
            let _ = tx.send(data);
            if answer {
                let body = br#"{"ok":true,"result":true}"#;
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(body).await;
            } else {
                while matches!(stream.read(&mut buf).await, Ok(n) if n > 0) {}
            }
        });
        (url, rx)
    }

    #[tokio::test]
    async fn an_upload_goes_whole_in_many_pieces() {
        let mut data = b"START".to_vec();
        data.extend((0..300_000u32).map(|i| i as u8));
        let path = std::env::temp_dir().join(format!("vaegram-bot-api-upload-{}", std::process::id()));
        std::fs::write(&path, &data).unwrap();
        let from_disk = Contents::of(crate::types::Upload::Path(&path)).await.unwrap();
        assert!(matches!(from_disk, Contents::File(_)), "a file is read into memory whole");
        for contents in [memory(&data), from_disk] {
            let (url, request) = receiving_server(true).await;
            let uploads = [("file0".to_owned(), "a.bin".to_owned(), contents)];
            let json = json!({ "chat_id": 1, "document": marker("file0") });
            let sent: bool =
                api(&url, Duration::from_secs(5)).call_with_files("sendDocument", &json, &uploads).await.unwrap();
            assert!(sent);

            let request = request.await.unwrap();
            let start = request.windows(5).position(|w| w == b"START").expect("the upload isn't in the request");
            assert_eq!(request.get(start..start + data.len()), Some(&data[..]));
        }
        std::fs::remove_file(&path).unwrap();
        let gone = Contents::of(crate::types::Upload::Path(&path)).await.unwrap_err();
        assert!(matches!(&gone, Error::Io(e) if e.kind() == std::io::ErrorKind::NotFound), "{gone:?}");
    }

    // A file under `/sys` reports 4096 bytes, whatever it holds.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_file_shorter_than_the_size_it_reports_goes_whole() {
        let path = std::path::Path::new("/sys/devices/system/cpu/online");
        let data = std::fs::read(path).unwrap();
        assert!(std::fs::metadata(path).unwrap().len() > data.len() as u64, "the file reports its real size");
        let (url, request) = receiving_server(true).await;
        let uploads =
            [("file0".to_owned(), "a.txt".to_owned(), Contents::of(crate::types::Upload::Path(path)).await.unwrap())];
        let json = json!({ "chat_id": 1, "document": marker("file0") });
        let sent: bool =
            api(&url, Duration::from_secs(5)).call_with_files("sendDocument", &json, &uploads).await.unwrap();
        assert!(sent);

        let part = [&b"\r\n\r\n"[..], &data[..], &b"\r\n--"[..]].concat();
        let request = request.await.unwrap();
        assert!(request.windows(part.len()).any(|w| w == part), "the file isn't in the request as it is");
    }

    #[tokio::test]
    async fn an_upload_left_unanswered_times_out() {
        let (url, _request) = receiving_server(false).await;
        let uploads = [("file0".to_owned(), "a.txt".to_owned(), memory(b"x"))];
        let json = json!({ "chat_id": 1, "document": marker("file0") });
        let api = api(&url, Duration::from_millis(150));
        let sent =
            tokio::time::timeout(Duration::from_secs(5), api.call_with_files::<bool>("sendDocument", &json, &uploads));
        let error = sent.await.expect("the upload waited for ever").unwrap_err();
        assert!(matches!(error, Error::Timeout), "{error:?}");
    }

    #[test]
    fn debug_hides_the_token() {
        let built = format!("{:?}", BotApi::new("123:secret").unwrap());
        assert!(built.contains("BotApi"), "{built}");
        assert!(!built.contains("secret") && !built.contains("123:"), "{built}");

        let builder = format!("{:?}", BotApi::builder("123:secret"));
        assert!(builder.contains("BotApiBuilder"), "{builder}");
        assert!(builder.contains("<redacted>"), "{builder}");
        assert!(!builder.contains("secret") && !builder.contains("123:"), "{builder}");
    }
}
