use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::Arc;

use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};
use serde_json::Value;

use crate::errors::Result;
use crate::types::Upload;

/// reqwest's byte buffer, named through its body so no other crate is needed for it. A clone shares the bytes.
pub(crate) type Bytes = <reqwest::Body as http_body::Body>::Data;

/// What an upload sends. A clone is cheap, so a request can go out again with the same uploads.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Contents {
    Memory(Bytes),
    /// A file opened and read anew by each try, so a big one never has to fit in memory.
    File(PathBuf),
}

impl Contents {
    /// What `upload` names. A path that may not be readable twice, such as a pipe, is read here.
    pub(crate) async fn of(upload: Upload<'_>) -> Result<Contents> {
        let path = match upload {
            Upload::Path(path) => path,
            Upload::Bytes { data, .. } => return Ok(Contents::Memory(data.to_vec().into())),
        };
        if tokio::fs::metadata(path).await?.is_file() {
            return Ok(Contents::File(path.to_owned()));
        }
        Ok(Contents::Memory(tokio::fs::read(path).await?.into()))
    }
}

/// A file to send: one Telegram already has, one it fetches from a URL, or bytes uploaded with the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputFile {
    /// The `file_id` of a file Telegram already has.
    FileId(String),
    /// An HTTP URL Telegram downloads the file from.
    Url(String),
    /// Bytes uploaded with the request, under this file name.
    Upload {
        /// The file name Telegram shows.
        name: String,
        /// The file's contents.
        data: Arc<[u8]>,
    },
}

impl InputFile {
    /// Bytes to upload under `name`.
    pub fn upload(name: impl Into<String>, data: impl Into<Arc<[u8]>>) -> Self {
        InputFile::Upload { name: name.into(), data: data.into() }
    }
}

/// An upload taken out of a request while it was serialized: its key, file name and contents.
pub(crate) type Attachment = (String, String, Contents);

/// The one key of the object that stands for an upload in a serialized request, until the multipart body is built.
/// No Bot API object has it, and no text a caller sets can become an object, so a file field is never guessed.
const UPLOAD_MARK: &str = "\u{0}upload";

/// The object that stands for the upload with this key in a serialized request.
pub(crate) fn marker(key: &str) -> Value {
    let mut object = serde_json::Map::new();
    object.insert(UPLOAD_MARK.into(), key.into());
    Value::Object(object)
}

/// The key of the upload `value` stands for, if it is a [`marker`].
pub(crate) fn marked(value: &Value) -> Option<&str> {
    match value {
        Value::Object(object) if object.len() == 1 => object.get(UPLOAD_MARK)?.as_str(),
        _ => None,
    }
}

/// Turns every marker inside `value` into the `attach://<key>` the Bot API reads in nested objects.
pub(crate) fn attach(value: &mut Value) {
    if let Some(key) = marked(value).map(str::to_owned) {
        *value = Value::String(format!("attach://{key}"));
        return;
    }
    match value {
        Value::Object(object) => object.values_mut().for_each(attach),
        Value::Array(items) => items.iter_mut().for_each(attach),
        _ => {}
    }
}

thread_local! {
    // Serialization is synchronous, so the uploads of one request are collected on the thread serializing it.
    static ATTACHMENTS: RefCell<Option<Vec<Attachment>>> = const { RefCell::new(None) };
}

/// Serializes `value` to JSON, replacing every upload with a [`marker`] and returning the uploads.
pub(crate) fn collect<T: Serialize>(value: &T) -> serde_json::Result<(Value, Vec<Attachment>)> {
    ATTACHMENTS.with(|a| *a.borrow_mut() = Some(Vec::new()));
    let json = serde_json::to_value(value);
    let uploads = ATTACHMENTS.with(|a| a.borrow_mut().take()).unwrap_or_default();
    Ok((json?, uploads))
}

impl Serialize for InputFile {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            InputFile::FileId(s) | InputFile::Url(s) => serializer.serialize_str(s),
            InputFile::Upload { name, data } => {
                let key = ATTACHMENTS.with(|a| -> std::result::Result<String, S::Error> {
                    let mut a = a.borrow_mut();
                    // Outside `collect` (plain `serde_json::to_string`) there is nowhere to put the bytes.
                    let refused = || <S::Error as serde::ser::Error>::custom("an upload can't be serialized here");
                    let list = a.as_mut().ok_or_else(refused)?;
                    let key = format!("file{}", list.len());
                    // The caller keeps its `Arc`, so the part needs bytes of its own.
                    list.push((key.clone(), name.clone(), Contents::Memory(data.to_vec().into())));
                    Ok(key)
                })?;
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry(UPLOAD_MARK, &key)?;
                map.end()
            }
        }
    }
}

impl<'de> serde::Deserialize<'de> for InputFile {
    // Only file ids and URLs come back from JSON; an upload never does.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Ok(if s.starts_with("http://") || s.starts_with("https://") { InputFile::Url(s) } else { InputFile::FileId(s) })
    }
}

#[cfg(test)]
mod tests {
    use super::{Contents, InputFile, attach, collect, marker};

    #[derive(serde::Serialize)]
    struct Send {
        chat_id: i64,
        document: InputFile,
        thumbnail: Option<InputFile>,
    }

    #[test]
    fn uploads_become_attachments_and_ids_stay_strings() {
        let send = Send { chat_id: 1, document: InputFile::upload("a.txt", b"hi".to_vec()), thumbnail: None };
        let (mut json, uploads) = collect(&send).unwrap();
        assert_eq!(json, serde_json::json!({"chat_id": 1, "document": marker("file0"), "thumbnail": null}));
        assert_eq!(uploads.len(), 1);
        let hi = Contents::Memory(b"hi".to_vec().into());
        assert_eq!(uploads[0], ("file0".to_owned(), "a.txt".to_owned(), hi));
        attach(&mut json);
        assert_eq!(json["document"], "attach://file0");

        let by_id = Send { chat_id: 1, document: InputFile::FileId("AgAD".into()), thumbnail: None };
        let (json, uploads) = collect(&by_id).unwrap();
        assert_eq!((json["document"].as_str(), uploads.len()), (Some("AgAD"), 0));
        assert!(serde_json::to_string(&Send { thumbnail: None, ..send }).is_err(), "an upload outside collect");
    }
}
