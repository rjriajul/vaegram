//! A sticker set's thumbnail in Bot API mode: the set is named only by its short name and its thumbnail only by a
//! `file_id`, and `download_media` reads it back (https://core.telegram.org/bots/api#stickerset).
#![cfg(feature = "bot-api")]

mod bot_api_stub;

use std::sync::Arc;

use serde_json::{Value, json};

use bot_api_stub::{Call, FILE_BYTES, Stub};

/// A document file id as the Bot API gives it out, decodable by the client.
const DOCUMENT: &str = "BQACAgQAAxkBAAIENGfeY4AfRquwTL2LpDrzqvFMVNt_AAL6C87kooIPtf__________HgQ";
/// The set as a bot names it.
const SET: &str = "pack";

/// A sticker set shaped as `getStickerSet` answers one, its own thumbnail a `PhotoSize` over `DOCUMENT`.
fn answers(call: &Call) -> Option<Result<Value, Value>> {
    Some(Ok(match call.method.as_str() {
        "getStickerSet" => json!({
            "name": SET,
            "title": "Pack",
            "sticker_type": "regular",
            "stickers": [{
                "file_id": DOCUMENT,
                "file_unique_id": "s",
                "type": "regular",
                "width": 512,
                "height": 512,
                "is_animated": false,
                "is_video": false,
                "emoji": "😀",
                "set_name": SET,
                "file_size": 100,
            }],
            "thumbnail": { "file_id": DOCUMENT, "file_unique_id": "u", "width": 100, "height": 100, "file_size": 5000 },
        }),
        _ => return None,
    }))
}

/// The set's `thumbnail` is a `PhotoSize` whose `file_id` is the `getFile` handle
/// (https://core.telegram.org/bots/api#stickerset): `download_media` looks the set up by its short name and fetches
/// that file id, rather than failing on a set id the Bot API never gave.
#[tokio::test]
async fn a_sticker_sets_thumbnail_downloads_by_its_file_id() {
    let mut stub = Stub::with(Vec::new(), Arc::new(answers)).await;
    let client = stub.client("bot_api_sticker_thumb").await;

    let set = client.get_sticker_set(SET).await.unwrap();
    assert_eq!(stub.next().await.body, json!({ "name": SET }));
    let thumb = set.thumbnail.expect("the set's thumbnail from getStickerSet");
    let bytes = client.download_media(thumb).await.unwrap();
    assert_eq!(bytes, FILE_BYTES);

    assert_eq!(stub.next().await.body, json!({ "name": SET }));
    let call = stub.next().await;
    assert_eq!(call.method, "getFile");
    assert_eq!(call.body["file_id"], json!(DOCUMENT));
}
