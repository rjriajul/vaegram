//! A keyboard Telegram would refuse fails with [`Error::InvalidKeyboard`] before anything is sent: no message
//! request, no name lookup and no file upload. The checks themselves are tested next to each keyboard type.

use vaegram::types::{
    ForceReply, InlineKeyboardButton, InlineKeyboardMarkup, InlineQueryResultArticle, InputMedia, PeerRef,
    ReplyKeyboardMarkup, Upload,
};
use vaegram::{Client, Error};

#[tokio::test]
async fn a_bad_keyboard_sends_no_message_request() {
    let (client, recorder) = Client::recording();
    let inline = InlineKeyboardMarkup::new([vec![InlineKeyboardButton::callback("Go", "")]]);
    let result = client.send_message(PeerRef::Me, "hi").reply_markup(inline).await;
    assert!(matches!(result, Err(Error::InvalidKeyboard { row: 1, button: 1, .. })), "{result:?}");

    let reply = ReplyKeyboardMarkup::default().text("Yes").placeholder("x".repeat(65));
    let result = client.send_message(PeerRef::Me, "hi").reply_markup(reply).await;
    assert!(matches!(result, Err(Error::InvalidKeyboard { row: 0, .. })), "{result:?}");

    let force_reply = ForceReply::new().placeholder("x".repeat(65));
    let result = client.send_message(PeerRef::Me, "hi").reply_markup(force_reply).await;
    assert!(matches!(result, Err(Error::InvalidKeyboard { row: 0, .. })), "{result:?}");

    assert!(recorder.calls().is_empty(), "a bad keyboard sent {:?}", recorder.calls());
}

#[tokio::test]
async fn a_bad_keyboard_uploads_nothing() {
    let (client, recorder) = Client::recording();
    let bad = || InlineKeyboardMarkup::new([vec![InlineKeyboardButton::callback("Go", "x".repeat(65))]]);

    let result = client.send_photo(PeerRef::Me, Upload::bytes("a.jpg", b"jpeg")).reply_markup(bad()).await;
    assert!(matches!(result, Err(Error::InvalidKeyboard { .. })), "{result:?}");

    let media = InputMedia::photo(Upload::bytes("b.jpg", b"jpeg"));
    let result = client.edit_message_media(PeerRef::Me, 10, media).reply_markup(bad()).await;
    assert!(matches!(result, Err(Error::InvalidKeyboard { .. })), "{result:?}");

    assert!(recorder.calls().is_empty(), "a bad keyboard sent {:?}", recorder.calls());
}

#[tokio::test]
async fn a_bad_keyboard_on_the_last_inline_result_sends_nothing() {
    let (client, recorder) = Client::recording();
    // Writing the first result would look up user 7 for its profile button, so it must not be written first.
    let lookup = InlineKeyboardMarkup::new([vec![InlineKeyboardButton::user_profile("Someone", 7)]]);
    let bad = InlineKeyboardMarkup::new([vec![InlineKeyboardButton::callback("Go", "")]]);
    let results = [
        InlineQueryResultArticle::new("First", "one").reply_markup(lookup),
        InlineQueryResultArticle::new("Last", "two").reply_markup(bad),
    ];
    let result = client.answer_inline_query(3, results).await;
    assert!(matches!(result, Err(Error::InvalidKeyboard { row: 1, button: 1, .. })), "{result:?}");
    assert!(recorder.calls().is_empty(), "a bad keyboard sent {:?}", recorder.calls());
}
