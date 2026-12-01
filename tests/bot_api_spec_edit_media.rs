//! Bot API 10.5 mappings for edits and media sends, against the local HTTP stub: the method each friendly call
//! sends, the fields it fills, which files go as multipart parts or `attach://` references, and what comes back.
#![cfg(feature = "bot-api")]
mod bot_api_stub;

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use vaegram::bot_api::Unsupported;
use vaegram::types::{FileSource, InlineKeyboardButton, InlineKeyboardMarkup, InlineMessageId, InputMedia, Upload};
use vaegram::{Client, Error};

use bot_api_stub::{Answer, Call, Part, Stub, error, message, number};

const USER: i64 = 7;
const GROUP: i64 = -42;
/// A supergroup, Bot API style.
const CHANNEL: i64 = -1_000_000_000_123;
/// File ids as the Bot API gives them out: one photo, one document.
const PHOTO: &str = "AgACAgIAAxkBAAIENGfeY4AfRquwTL2LpDrzqvFMVNt_AAIG9DEbXX3wSq3oI7t_PqQGAQADAgADbQADNgQ";
const DOCUMENT: &str = "BQACAgQAAxkBAAIENGfeY4AfRquwTL2LpDrzqvFMVNt_AAL6C87kooIPtf__________HgQ";
/// A Bot API `inline_message_id` naming data center 0, the one a client in Bot API mode counts as its own, so the
/// edit never tries to reach another data center.
const INLINE: &str = "AAAAABXNWwcAAAAAKgAAAAcAAAAAAAAA";

async fn client(stub: &Stub) -> Client {
    stub.client("bot_api_spec_edit_media").await
}

fn keyboard() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new([vec![InlineKeyboardButton::callback("Tap", "tap")]])
}

fn keyboard_json() -> Value {
    json!({ "inline_keyboard": [[{ "text": "Tap", "callback_data": "tap" }]] })
}

fn part(call: &Call, field: &str) -> Part {
    call.files.iter().find(|p| p.field == field).cloned().unwrap_or_else(|| panic!("no {field} part"))
}

fn media_field(call: &Call) -> Value {
    serde_json::from_str(call.body["media"].as_str().expect("media as a multipart text field")).unwrap()
}

fn closed_poll() -> Value {
    json!({
        "id": "5001",
        "question": "Pick one",
        "options": [
            { "persistent_id": "opt-a", "text": "A", "voter_count": 3 },
            { "persistent_id": "opt-b", "text": "B", "voter_count": 1 },
        ],
        "total_voter_count": 4,
        "is_closed": true,
        "is_anonymous": true,
        "type": "regular",
        "allows_multiple_answers": false,
        "allows_revoting": true,
        "members_only": false,
    })
}

#[tokio::test]
async fn edit_message_text_sends_the_text_and_its_entities() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = client(&stub).await;

    let edited = client.edit_message_text(USER, 50, "<b>Hi</b>").html().await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "editMessageText");
    assert_eq!((&call.body["chat_id"], &call.body["message_id"]), (&json!(USER), &json!(50)));
    assert_eq!(call.body["text"], json!("Hi"));
    assert_eq!(call.body["entities"], json!([{ "type": "bold", "offset": 0, "length": 2 }]));
    assert!(call.body.get("caption").is_none(), "editMessageText takes text, not a caption");
    assert_eq!((edited.id, edited.chat.id, edited.text()), (50, USER, "Hi"));
}

#[tokio::test]
async fn a_caption_edit_falls_back_to_edit_message_caption() {
    // Telegram answers editMessageText on a media message with this refusal; the bridge should retry as a caption.
    // The caption it reads back needs the media, which `Message::caption` requires to call the text a caption.
    let answer: Answer = Arc::new(|call: &Call| -> Option<Result<Value, Value>> {
        match call.method.as_str() {
            "editMessageText" => Some(Err(error(400, "Bad Request: there is no text in the message to edit"))),
            "editMessageCaption" => {
                let mut edited = message(number(&call.body["message_id"]), &call.body);
                edited["document"] = json!({ "file_id": DOCUMENT, "file_unique_id": "d" });
                Some(Ok(edited))
            }
            _ => None,
        }
    });
    let mut stub = Stub::with(vec![Vec::new()], answer).await;
    let client = client(&stub).await;

    let edited = client.edit_message_caption(USER, 60, "<i>cap</i>").html().show_caption_above_media().await.unwrap();
    let first = stub.next().await;
    assert_eq!(first.method, "editMessageText");
    assert_eq!(first.body["text"], json!("cap"));

    let second = stub.next().await;
    assert_eq!(second.method, "editMessageCaption");
    assert_eq!((&second.body["chat_id"], &second.body["message_id"]), (&json!(USER), &json!(60)));
    assert_eq!(second.body["caption"], json!("cap"));
    assert_eq!(second.body["caption_entities"], json!([{ "type": "italic", "offset": 0, "length": 3 }]));
    assert_eq!(second.body["show_caption_above_media"], json!(true));
    assert!(second.body.get("text").is_none());
    assert_eq!(edited.caption(), Some("cap"));
}

#[tokio::test]
async fn edit_message_reply_markup_sends_the_keyboard_and_no_text() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = client(&stub).await;

    let edited = client.edit_message_reply_markup(GROUP, 50, Some(keyboard())).await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "editMessageReplyMarkup");
    assert_eq!((&call.body["chat_id"], &call.body["message_id"]), (&json!(GROUP), &json!(50)));
    assert_eq!(call.body["reply_markup"], keyboard_json());
    assert!(call.body.get("text").is_none());
    assert!(call.body.get("caption").is_none());
    assert_eq!(edited.id, 50);
}

#[tokio::test]
async fn edit_message_media_with_an_upload_uses_attach_references() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = client(&stub).await;

    let video = InputMedia::video(Upload::bytes("clip.mp4", b"video"))
        .thumb(Upload::bytes("thumb.jpg", b"jpeg"))
        .duration(12)
        .has_spoiler();
    let edited = client.edit_message_media(USER, 50, video).await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "editMessageMedia");
    assert_eq!((number(&call.body["chat_id"]), number(&call.body["message_id"])), (USER, 50));
    // The media object goes as one text field, with its uploads named by the parts attached to the request.
    assert_eq!(
        media_field(&call),
        json!({
            "type": "video",
            "media": "attach://file0",
            "thumbnail": "attach://file1",
            "duration": 12,
            "has_spoiler": true,
        })
    );
    assert_eq!(
        part(&call, "file0"),
        Part { field: "file0".into(), filename: "clip.mp4".into(), data: b"video".to_vec() }
    );
    assert_eq!(
        part(&call, "file1"),
        Part { field: "file1".into(), filename: "thumb.jpg".into(), data: b"jpeg".to_vec() }
    );
    assert_eq!(edited.id, 50);
}

#[tokio::test]
async fn edit_message_live_location_sends_the_new_point() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = client(&stub).await;

    let edited = client
        .edit_message_live_location(USER, 77, 51.5, -0.12)
        .horizontal_accuracy(30)
        .heading(90)
        .live_period(600)
        .await
        .unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "editMessageLiveLocation");
    assert_eq!((&call.body["chat_id"], &call.body["message_id"]), (&json!(USER), &json!(77)));
    assert_eq!(call.body["latitude"], json!(51.5));
    assert_eq!(call.body["longitude"], json!(-0.12));
    assert_eq!(call.body["horizontal_accuracy"], json!(30));
    assert_eq!(call.body["heading"], json!(90));
    assert_eq!(call.body["live_period"], json!(600));
    assert_eq!(edited.id, 77);
}

#[tokio::test]
async fn stop_message_live_location_sends_no_point() {
    // Stopping by chat and message answers the edited message; `true` is only for an inline message.
    let answer: Answer = Arc::new(|call: &Call| -> Option<Result<Value, Value>> {
        (call.method == "stopMessageLiveLocation").then(|| Ok(message(number(&call.body["message_id"]), &call.body)))
    });
    let mut stub = Stub::with(vec![Vec::new()], answer).await;
    let client = client(&stub).await;

    let edited = client.stop_message_live_location(USER, 77).reply_markup(keyboard()).await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "stopMessageLiveLocation");
    assert_eq!((&call.body["chat_id"], &call.body["message_id"]), (&json!(USER), &json!(77)));
    assert_eq!(call.body["reply_markup"], keyboard_json());
    // Stopping takes no coordinates and no period: the message keeps the point it has.
    for field in ["latitude", "longitude", "live_period", "heading", "horizontal_accuracy"] {
        assert!(call.body.get(field).is_none(), "stopMessageLiveLocation must not carry {field}");
    }
    assert_eq!(edited.id, 77);
}

#[tokio::test]
async fn stop_poll_sends_stop_poll_and_keeps_the_keyboard() {
    let answer: Answer = Arc::new(|call: &Call| -> Option<Result<Value, Value>> {
        if call.method == "stopPoll" { Some(Ok(closed_poll())) } else { None }
    });
    let mut stub = Stub::with(vec![Vec::new()], answer).await;
    let client = client(&stub).await;

    let edited = client.stop_poll(USER, 55).reply_markup(keyboard()).await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "stopPoll");
    assert_eq!((&call.body["chat_id"], &call.body["message_id"]), (&json!(USER), &json!(55)));
    assert_eq!(call.body["reply_markup"], keyboard_json());

    assert_eq!((edited.id, edited.chat.id), (55, USER));
    assert!(edited.text().is_empty(), "the answer is the poll alone, with no text");
    let poll = edited.poll().expect("the closed poll");
    assert!(poll.is_closed);
    assert_eq!(poll.question, "Pick one");
    assert_eq!(poll.options.iter().map(|o| o.voter_count).collect::<Vec<_>>(), [3, 1]);
}

#[tokio::test]
async fn a_video_by_file_id_carries_its_dimensions_flags_and_cover() {
    // A video comes back as a message whose `video` carries the caption: `Message::caption` reads it only there.
    let answer: Answer = Arc::new(|call: &Call| -> Option<Result<Value, Value>> {
        (call.method == "sendVideo").then(|| {
            let mut sent = message(60, &call.body);
            sent["video"] = json!({
                "file_id": DOCUMENT, "file_unique_id": "d", "width": 640, "height": 360, "duration": 12
            });
            Ok(sent)
        })
    });
    let mut stub = Stub::with(vec![Vec::new()], answer).await;
    let client = client(&stub).await;

    let sent = client
        .send_video(USER, FileSource::file_id(DOCUMENT).unwrap())
        .cover(FileSource::file_id(PHOTO).unwrap())
        .duration(12)
        .width(640)
        .height(360)
        .start_timestamp(5)
        .supports_streaming()
        .has_spoiler()
        .show_caption_above_media()
        .caption("<b>a😀</b>b")
        .html()
        .await
        .unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "sendVideo");
    assert!(call.files.is_empty(), "a file id goes in the JSON body");
    assert_eq!((&call.body["video"], &call.body["cover"]), (&json!(DOCUMENT), &json!(PHOTO)));
    assert_eq!(
        (&call.body["duration"], &call.body["width"], &call.body["height"]),
        (&json!(12), &json!(640), &json!(360))
    );
    assert_eq!(call.body["start_timestamp"], json!(5));
    assert_eq!(call.body["supports_streaming"], json!(true));
    assert_eq!(call.body["has_spoiler"], json!(true));
    assert_eq!(call.body["show_caption_above_media"], json!(true));
    assert_eq!(call.body["caption"], json!("a😀b"));
    // The emoji is two UTF-16 units, so the bold run is three units long.
    assert_eq!(call.body["caption_entities"], json!([{ "type": "bold", "offset": 0, "length": 3 }]));
    assert_eq!(sent.caption(), Some("a😀b"));
}

#[tokio::test]
async fn a_video_upload_puts_the_file_and_thumbnail_in_parts() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = client(&stub).await;

    client
        .send_video(USER, Upload::bytes("clip.mp4", b"video"))
        .thumb(Upload::bytes("thumb.jpg", b"jpeg"))
        .duration(12)
        .supports_streaming()
        .await
        .unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "sendVideo");
    assert_eq!(
        part(&call, "video"),
        Part { field: "video".into(), filename: "clip.mp4".into(), data: b"video".to_vec() }
    );
    assert_eq!(
        part(&call, "thumbnail"),
        Part { field: "thumbnail".into(), filename: "thumb.jpg".into(), data: b"jpeg".to_vec() }
    );
    // The uploads are parts, not fields, and a multipart field is a string.
    assert!(call.body.get("video").is_none());
    assert!(call.body.get("thumbnail").is_none());
    assert_eq!(number(&call.body["chat_id"]), USER);
    assert_eq!((&call.body["duration"], &call.body["supports_streaming"]), (&json!("12"), &json!("true")));
}

#[tokio::test]
async fn an_audio_by_file_id_names_its_performer_and_title() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = client(&stub).await;

    client
        .send_audio(USER, FileSource::file_id(DOCUMENT).unwrap())
        .caption("song")
        .duration(200)
        .performer("Band")
        .title("Track")
        .await
        .unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "sendAudio");
    assert_eq!(call.body["audio"], json!(DOCUMENT));
    assert_eq!(
        (&call.body["duration"], &call.body["performer"], &call.body["title"]),
        (&json!(200), &json!("Band"), &json!("Track"))
    );
    assert_eq!(call.body["caption"], json!("song"));
    // SendAudio takes no size, no spoiler and no caption placement.
    for field in ["width", "height", "has_spoiler", "show_caption_above_media"] {
        assert!(call.body.get(field).is_none(), "sendAudio must not carry {field}");
    }
}

#[tokio::test]
async fn a_voice_note_carries_its_caption_and_duration() {
    // A voice note comes back as a message whose `voice` carries the caption, as `Message::caption` reads it.
    let answer: Answer = Arc::new(|call: &Call| -> Option<Result<Value, Value>> {
        (call.method == "sendVoice").then(|| {
            let mut sent = message(60, &call.body);
            sent["voice"] = json!({ "file_id": DOCUMENT, "file_unique_id": "d", "duration": 7 });
            Ok(sent)
        })
    });
    let mut stub = Stub::with(vec![Vec::new()], answer).await;
    let client = client(&stub).await;

    let sent = client
        .send_voice(USER, FileSource::file_id(DOCUMENT).unwrap())
        .caption("<b>note</b>")
        .html()
        .duration(7)
        .await
        .unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "sendVoice");
    assert_eq!(call.body["voice"], json!(DOCUMENT));
    assert_eq!(call.body["duration"], json!(7));
    assert_eq!(call.body["caption"], json!("note"));
    assert_eq!(call.body["caption_entities"], json!([{ "type": "bold", "offset": 0, "length": 4 }]));
    assert!(call.body.get("width").is_none(), "sendVoice takes no width");
    assert_eq!(sent.caption(), Some("note"));
}

#[tokio::test]
async fn a_video_note_is_round_and_takes_no_caption() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = client(&stub).await;

    client.send_video_note(USER, FileSource::file_id(DOCUMENT).unwrap()).length(240).duration(5).await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "sendVideoNote");
    assert_eq!(call.body["video_note"], json!(DOCUMENT));
    // SendVideoNote's diameter is `length`; it has no width or height.
    assert_eq!((&call.body["length"], &call.body["duration"]), (&json!(240), &json!(5)));
    assert!(call.body.get("width").is_none());
    assert!(call.body.get("height").is_none());
    assert!(call.body.get("caption").is_none(), "a video note takes no caption");
    assert!(call.body.get("caption_entities").is_none());
}

#[tokio::test]
async fn an_animation_carries_its_dimensions_and_spoiler() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = client(&stub).await;

    client
        .send_animation(USER, FileSource::file_id(DOCUMENT).unwrap())
        .duration(3)
        .width(320)
        .height(240)
        .has_spoiler()
        .show_caption_above_media()
        .await
        .unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "sendAnimation");
    assert_eq!(call.body["animation"], json!(DOCUMENT));
    assert_eq!(
        (&call.body["duration"], &call.body["width"], &call.body["height"]),
        (&json!(3), &json!(320), &json!(240))
    );
    assert_eq!((&call.body["has_spoiler"], &call.body["show_caption_above_media"]), (&json!(true), &json!(true)));
    assert!(call.body.get("supports_streaming").is_none(), "sendAnimation takes no streaming flag");
}

#[tokio::test]
async fn a_sticker_sends_its_emoji_and_no_caption() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = client(&stub).await;

    client.send_sticker(USER, FileSource::file_id(DOCUMENT).unwrap()).emoji("🙂").await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "sendSticker");
    assert_eq!((&call.body["sticker"], &call.body["emoji"]), (&json!(DOCUMENT), &json!("🙂")));
    for field in ["caption", "caption_entities", "duration", "has_spoiler", "show_caption_above_media"] {
        assert!(call.body.get(field).is_none(), "sendSticker must not carry {field}");
    }
}

#[tokio::test]
async fn a_live_photo_sends_the_still_and_the_video() {
    // A live photo comes back as a message whose `photo` carries the caption, as `Message::caption` reads it.
    let answer: Answer = Arc::new(|call: &Call| -> Option<Result<Value, Value>> {
        (call.method == "sendLivePhoto").then(|| {
            let mut sent = message(60, &call.body);
            sent["photo"] = json!([{ "file_id": PHOTO, "file_unique_id": "p", "width": 1280, "height": 720 }]);
            Ok(sent)
        })
    });
    let mut stub = Stub::with(vec![Vec::new()], answer).await;
    let client = client(&stub).await;

    let sent = client
        .send_live_photo(USER, FileSource::file_id(PHOTO).unwrap(), FileSource::file_id(DOCUMENT).unwrap())
        .caption("motion")
        .has_spoiler()
        .await
        .unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "sendLivePhoto");
    // The still is `photo`, the video that plays when it's held is `live_photo`.
    assert_eq!((&call.body["photo"], &call.body["live_photo"]), (&json!(PHOTO), &json!(DOCUMENT)));
    assert_eq!(call.body["caption"], json!("motion"));
    assert_eq!(call.body["has_spoiler"], json!(true));
    assert!(call.body.get("media").is_none(), "sendLivePhoto names neither file `media`");
    assert!(call.body.get("duration").is_none(), "sendLivePhoto takes no duration");
    assert_eq!(sent.caption(), Some("motion"));
}

#[tokio::test]
async fn an_album_with_a_video_upload_goes_as_one_send_media_group() {
    // `sendMediaGroup` answers an array of messages, which the stub has no default for.
    let answer: Answer = Arc::new(|call: &Call| -> Option<Result<Value, Value>> {
        (call.method == "sendMediaGroup").then(|| Ok(json!([message(71, &call.body), message(70, &call.body)])))
    });
    let mut stub = Stub::with(vec![Vec::new()], answer).await;
    let client = client(&stub).await;

    let video = InputMedia::video(Upload::bytes("clip.mp4", b"video"))
        .thumb(Upload::bytes("thumb.jpg", b"jpeg"))
        .duration(12)
        .has_spoiler();
    let photo = InputMedia::photo(FileSource::file_id(PHOTO).unwrap()).caption("still");
    let sent = client.send_media_group(USER, [video, photo]).await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "sendMediaGroup");
    assert_eq!(number(&call.body["chat_id"]), USER);
    assert_eq!(
        media_field(&call),
        json!([
            {
                "type": "video",
                "media": "attach://file0",
                "thumbnail": "attach://file1",
                "duration": 12,
                "has_spoiler": true,
            },
            { "type": "photo", "media": PHOTO, "caption": "still" },
        ])
    );
    assert_eq!(part(&call, "file0").filename, "clip.mp4");
    assert_eq!(part(&call, "file1").filename, "thumb.jpg");
    assert!(call.body.get("video").is_none());
    // The messages come back sorted by id, whatever order the answer had.
    assert_eq!(sent.iter().map(|m| m.id).collect::<Vec<_>>(), [70, 71]);
}

#[tokio::test]
async fn a_document_can_turn_off_content_type_detection() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = client(&stub).await;

    client
        .send_document(USER, FileSource::file_id(DOCUMENT).unwrap())
        .caption("report")
        .disable_content_type_detection()
        .await
        .unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "sendDocument");
    assert_eq!(call.body["document"], json!(DOCUMENT));
    assert_eq!(call.body["caption"], json!("report"));
    assert_eq!(call.body["disable_content_type_detection"], json!(true));
}

#[tokio::test]
async fn delete_messages_of_a_channel_names_the_chat() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = client(&stub).await;

    client.delete_messages(CHANNEL, &[10, 11]).await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "deleteMessages");
    assert_eq!(call.body["chat_id"], json!(CHANNEL));
    assert_eq!(call.body["message_ids"], json!([10, 11]));
}

#[tokio::test]
async fn delete_messages_of_a_private_chat_names_the_chat() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = client(&stub).await;

    // The caller named the chat, so the Bot API request must not depend on having seen the message first.
    let result = client.delete_messages(USER, &[4242]).await;
    assert!(result.is_ok(), "deleteMessages names the chat the caller gave: {result:?}");
    let call = stub.next().await;
    assert_eq!(call.method, "deleteMessages");
    assert_eq!(call.body["chat_id"], json!(USER));
    assert_eq!(call.body["message_ids"], json!([4242]));
}

#[tokio::test]
async fn a_delete_only_for_this_account_is_refused_outside_a_channel() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = client(&stub).await;

    // deleteMessages has no "for me" mode, so the request cannot mean what the caller asked.
    let error = client.delete_messages(USER, &[4242]).revoke(false).await.unwrap_err();
    assert_eq!(
        error.downcast_ref::<Unsupported>().map(Unsupported::what),
        Some("deleting messages only for this account")
    );
    assert!(stub.calls_within(Duration::from_millis(100)).await.is_empty(), "nothing is sent");
}

#[tokio::test]
async fn a_channel_delete_only_for_this_account_still_deletes_for_everyone() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = client(&stub).await;

    // A channel has no "for me" delete, so the flag changes nothing and the request goes as usual.
    client.delete_messages(CHANNEL, &[10]).revoke(false).await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "deleteMessages");
    assert_eq!(call.body["chat_id"], json!(CHANNEL));
    assert_eq!(call.body["message_ids"], json!([10]));
}

#[tokio::test]
async fn a_paid_media_send_maps_to_send_paid_media() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = client(&stub).await;

    let result = client
        .send_paid_media(USER, 5, [InputMedia::photo(FileSource::file_id(PHOTO).unwrap())])
        .payload("p-1")
        .caption("paid")
        .await;
    assert!(result.is_ok(), "Bot API 10.5 has sendPaidMedia: {result:?}");
    let call = stub.next().await;
    assert_eq!(call.method, "sendPaidMedia");
    assert_eq!(number(&call.body["chat_id"]), USER);
    assert_eq!(call.body["star_count"], json!(5));
    assert_eq!(call.body["payload"], json!("p-1"));
    assert_eq!(call.body["caption"], json!("paid"));
    assert_eq!(call.body["media"][0]["type"], json!("photo"));
    assert_eq!(call.body["media"][0]["media"], json!(PHOTO));
}

#[tokio::test]
async fn an_inline_message_edit_sends_inline_message_id() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = client(&stub).await;

    let id: InlineMessageId = INLINE.parse().unwrap();
    let result = client.edit_inline_text(id, "hi").await;
    assert!(result.is_ok(), "Bot API 10.5 edits inline messages: {result:?}");
    let call = stub.next().await;
    assert_eq!(call.method, "editMessageText");
    assert_eq!(call.body["inline_message_id"], json!(INLINE));
    assert!(call.body.get("chat_id").is_none(), "an inline edit names no chat");
    assert!(call.body.get("message_id").is_none(), "an inline edit names no message");
}

#[tokio::test]
async fn a_voice_note_cannot_be_edited_as_media() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = client(&stub).await;

    let media = InputMedia::voice(FileSource::file_id(DOCUMENT).unwrap());
    let result = client.edit_message_media(USER, 50, media).await;
    // editMessageMedia's InputMedia has no voice kind.
    assert!(matches!(result, Err(Error::InvalidArgument(_))), "{result:?}");
    assert!(stub.calls_within(Duration::from_millis(100)).await.is_empty(), "nothing is sent");
}
