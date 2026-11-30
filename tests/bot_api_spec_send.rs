//! What the bridge fills in for the sends that carry no file: the chat id forms, replies, topics, link previews,
//! keyboards, the send flags, polls, forwards, drafts and ephemeral sends. One block per mapping, checked against
//! `tools/botapi/spec.json`. A test that fails today states what the spec says and is named after it.
#![cfg(feature = "bot-api")]

mod bot_api_stub;

use std::sync::Arc;

use serde_json::{Value, json};
use vaegram::types::{
    ButtonStyle, ForceReply, InlineKeyboardButton, InlineKeyboardMarkup, InputPollMedia, InputPollOption,
    InputRichMessage, KeyboardButton, LinkPreviewOptions, ReplyKeyboardMarkup, ReplyKeyboardRemove, ReplyParameters,
    Text,
};

use bot_api_stub::{Call, Stub, message, number};

/// A user.
const USER: i64 = 7;
/// A basic group, Bot API style.
const GROUP: i64 = -42;
/// A supergroup, Bot API style.
const CHANNEL: i64 = -1_000_000_000_123;

/// A send to each kind of chat names the id the Bot API uses: a user as it is, a group negated, a supergroup -100…
#[tokio::test]
async fn a_send_names_the_chat_in_bot_api_form() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_send").await;

    client.send_message(USER, "hi").await.unwrap();
    assert_eq!(stub.next().await.body["chat_id"], json!(USER));

    client.send_message(GROUP, "hi").await.unwrap();
    assert_eq!(stub.next().await.body["chat_id"], json!(GROUP));

    client.send_message(CHANNEL, "hi").await.unwrap();
    assert_eq!(stub.next().await.body["chat_id"], json!(CHANNEL));
}

/// A reply carries the quoted text and its entities, with the offsets Telegram counts: UTF-16 code units, so the
/// bold part after an emoji starts at 2.
#[tokio::test]
async fn a_reply_quote_keeps_utf16_entity_offsets() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_send").await;

    let quote = Text::new().plain("😀").bold("hi");
    let reply = ReplyParameters::new(5).quote(quote).quote_position(2);
    client.send_message(GROUP, "re").reply_to(reply).await.unwrap();

    let body = stub.next().await.body;
    let expected = json!({
        "message_id": 5,
        "quote": "😀hi",
        "quote_entities": [{ "type": "bold", "offset": 2, "length": 2 }],
        "quote_position": 2,
    });
    assert_eq!(body["reply_parameters"], expected);
}

/// A reply to a message in another chat names that chat beside the message id.
#[tokio::test]
async fn a_reply_to_another_chat_names_it() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_send").await;

    let reply = ReplyParameters::new(5).chat_id(GROUP);
    client.send_message(USER, "re").reply_to(reply).await.unwrap();
    let body = stub.next().await.body;
    assert_eq!(body["reply_parameters"], json!({ "message_id": 5, "chat_id": GROUP }));
}

/// A location sent into a forum topic travels as MTProto's reply to the topic's first message, which the Bot API
/// reads as `reply_parameters.message_id`, with no `message_thread_id`.
#[tokio::test]
async fn a_media_send_into_a_topic_replies_to_the_topic() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_send").await;

    client.send_location(CHANNEL, 51.5, -0.12).message_thread_id(9).await.unwrap();
    let body = stub.next().await.body;
    assert_eq!(body["reply_parameters"], json!({ "message_id": 9 }));
    assert!(body.get("message_thread_id").is_none(), "{body}");
}

/// The send flags and the effect reach the request under the Bot API's names.
#[tokio::test]
async fn the_send_flags_and_effect_reach_the_request() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_send").await;

    client
        .send_message(USER, "quiet and paid")
        .disable_notification()
        .protect_content()
        .allow_paid_broadcast()
        .message_effect_id(77)
        .await
        .unwrap();

    let body = stub.next().await.body;
    let flags = (&body["disable_notification"], &body["protect_content"], &body["allow_paid_broadcast"]);
    assert_eq!(flags, (&json!(true), &json!(true), &json!(true)));
    assert_eq!(body["message_effect_id"], json!("77"));
}

/// A preview that is off and shown above the text reaches the request as `link_preview_options`.
#[tokio::test]
async fn a_disabled_preview_is_disabled_and_above_the_text() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_send").await;

    let preview = LinkPreviewOptions::new().is_disabled(true).show_above_text(true);
    client.send_message(USER, "https://example.com").link_preview_options(preview).await.unwrap();

    let body = stub.next().await.body;
    assert_eq!(body["link_preview_options"], json!({ "is_disabled": true, "show_above_text": true }));
}

/// A chosen link preview names its URL in `link_preview_options`, as `editMessageText` does.
#[tokio::test]
async fn a_chosen_link_preview_carries_its_url() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_send").await;

    // The Bot API previews this URL instead of the first one in the text.
    let preview = LinkPreviewOptions::new().url("https://example.com").prefer_large_media(true);
    client.send_message(USER, "see the page").link_preview_options(preview).await.unwrap();

    let call = stub.next().await;
    assert_eq!(call.method, "sendMessage");
    assert_eq!(call.body["link_preview_options"]["url"], json!("https://example.com"));
    assert_eq!(call.body["link_preview_options"]["prefer_large_media"], json!(true));
}

/// An inline keyboard goes out with its buttons, their actions and their colours.
#[tokio::test]
async fn an_inline_keyboard_keeps_its_buttons_and_styles() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_send").await;

    let keyboard = InlineKeyboardMarkup::new([vec![
        InlineKeyboardButton::callback("Yes", "yes").style(ButtonStyle::Success),
        InlineKeyboardButton::url("Source", "https://github.com/rjriajul/vaegram"),
    ]]);
    client.send_message(USER, "pick").reply_markup(keyboard).await.unwrap();

    let body = stub.next().await.body;
    let expected = json!({
        "inline_keyboard": [[
            { "text": "Yes", "callback_data": "yes", "style": "success" },
            { "text": "Source", "url": "https://github.com/rjriajul/vaegram" },
        ]],
    });
    assert_eq!(body["reply_markup"], expected);
}

/// A reply keyboard keeps its rows and its display flags.
#[tokio::test]
async fn a_reply_keyboard_keeps_its_rows_and_flags() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_send").await;

    let keyboard = ReplyKeyboardMarkup::new([vec![KeyboardButton::new("One"), KeyboardButton::new("Two")]])
        .one_time(true)
        .persistent(true)
        .selective(true)
        .placeholder("pick one");
    client.send_message(GROUP, "choose").reply_markup(keyboard).await.unwrap();

    let body = stub.next().await.body;
    let markup = &body["reply_markup"];
    assert_eq!(markup["keyboard"], json!([[{ "text": "One" }, { "text": "Two" }]]), "{body}");
    let flags = (&markup["resize_keyboard"], &markup["one_time_keyboard"], &markup["is_persistent"]);
    assert_eq!(flags, (&json!(true), &json!(true), &json!(true)));
    assert_eq!(markup["selective"], json!(true));
    assert_eq!(markup["input_field_placeholder"], json!("pick one"));
}

/// A reply keyboard can ask for a reply, as `ReplyKeyboardMarkup.force_reply` does, and the Bot API has the field.
#[tokio::test]
async fn a_reply_keyboard_can_still_force_a_reply() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_send").await;

    let keyboard = ReplyKeyboardMarkup::new([vec![KeyboardButton::new("One")]]).force_reply(true);
    client.send_message(GROUP, "answer me").reply_markup(keyboard).await.unwrap();

    let body = stub.next().await.body;
    assert_eq!(body["reply_markup"]["force_reply"], json!(true), "{body}");
}

/// Removing the keyboard and forcing a reply go out as the Bot API's own objects.
#[tokio::test]
async fn a_keyboard_is_removed_or_forced_by_name() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_send").await;

    client.send_message(USER, "clean").reply_markup(ReplyKeyboardRemove::default()).await.unwrap();
    let body = stub.next().await.body;
    assert_eq!(body["reply_markup"], json!({ "remove_keyboard": true, "selective": false }));

    let force = ForceReply::new().selective(true).placeholder("why?");
    client.send_message(USER, "tell me").reply_markup(force).await.unwrap();
    let body = stub.next().await.body;
    let expected = json!({ "force_reply": true, "selective": true, "input_field_placeholder": "why?" });
    assert_eq!(body["reply_markup"], expected);
}

/// A button that asks for users is carried by the Bot API's `request_users`.
#[tokio::test]
async fn a_button_that_asks_for_users_goes_out() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_send").await;

    let button =
        KeyboardButton::new("Pick").request_users(vaegram::types::KeyboardButtonRequestUsers::new(77).max_quantity(3));
    let keyboard = ReplyKeyboardMarkup::new([vec![button]]);
    client.send_message(USER, "pick a user").reply_markup(keyboard).await.unwrap();

    let body = stub.next().await.body;
    assert_eq!(body["reply_markup"]["keyboard"][0][0]["request_users"]["request_id"], json!(77), "{body}");
}

/// A dice send without a chosen emoji names the die.
#[tokio::test]
async fn a_dice_send_defaults_to_the_die() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_send").await;

    client.send_dice(USER).await.unwrap();
    assert_eq!(stub.next().await.body["emoji"], json!("🎲"));
}

/// A contact keeps its last name and vCard when it has them.
#[tokio::test]
async fn a_contact_keeps_its_last_name_and_vcard() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_send").await;

    client.send_contact(USER, "+15550100", "Ann").last_name("Doe").vcard("BEGIN:VCARD").await.unwrap();
    let body = stub.next().await.body;
    let fields = (&body["phone_number"], &body["first_name"], &body["last_name"], &body["vcard"]);
    assert_eq!(fields, (&json!("+15550100"), &json!("Ann"), &json!("Doe"), &json!("BEGIN:VCARD")));
}

/// A venue's Google Places id and type go under the Bot API's Google names, and no Foursquare id is sent.
#[tokio::test]
async fn a_venue_can_carry_a_google_place_id() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_send").await;

    client
        .send_venue(USER, 1.5, 2.5, "Cafe", "Main St")
        .google_place_id("ChIJ")
        .google_place_type("cafe")
        .await
        .unwrap();

    let body = stub.next().await.body;
    let fields = (&body["google_place_id"], &body["google_place_type"]);
    assert_eq!(fields, (&json!("ChIJ"), &json!("cafe")));
    assert!(body.get("foursquare_id").is_none(), "{body}");
}

/// A live location keeps its accuracy, heading and alert distance.
#[tokio::test]
async fn a_live_location_keeps_its_accuracy_and_alert_distance() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_send").await;

    client
        .send_location(USER, 51.5, -0.12)
        .horizontal_accuracy(25)
        .live_period(900)
        .heading(90)
        .proximity_alert_radius(100)
        .await
        .unwrap();

    let body = stub.next().await.body;
    let fields = (&body["horizontal_accuracy"], &body["live_period"], &body["heading"]);
    assert_eq!(fields, (&json!(25), &json!(900), &json!(90)));
    assert_eq!(number(&body["proximity_alert_radius"]), 100);
}

/// A regular poll's settings go out under the Bot API's names.
#[tokio::test]
async fn a_poll_keeps_its_settings() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_send").await;

    client
        .send_poll(USER, "Lunch?", ["Pizza", "Soup"])
        .public_voters()
        .allows_multiple_answers()
        .shuffle_options()
        .hide_results_until_closes()
        .allow_adding_options()
        .open_period(60)
        .members_only()
        .country_codes(["US", "DE"])
        .await
        .unwrap();

    let body = stub.next().await.body;
    let expected = json!({
        "is_anonymous": false,
        "type": "regular",
        "allows_multiple_answers": true,
        "shuffle_options": true,
        "hide_results_until_closes": true,
        "allow_adding_options": true,
        "members_only": true,
        "open_period": 60,
        "country_codes": ["US", "DE"],
        "allows_revoting": true,
    });
    for (key, value) in expected.as_object().unwrap() {
        let key = key.as_str();
        assert_eq!(&body[key], value, "{key}: {body}");
    }
}

/// A poll's description can hold a place, as the Bot API's `InputPollMedia` allows.
#[tokio::test]
async fn a_poll_description_can_hold_a_place() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_send").await;

    client
        .send_poll(USER, "Where?", ["Here", "There"])
        .description_media(InputPollMedia::location(1.5, 2.5))
        .await
        .unwrap();

    let body = stub.next().await.body;
    assert_eq!(body["media"], json!({ "type": "location", "latitude": 1.5, "longitude": 2.5 }), "{body}");
}

/// A poll option can hold a link: the Bot API's `InputPollOptionMedia` lists `InputMediaLink`.
#[tokio::test]
async fn a_poll_option_can_hold_a_link() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_send").await;

    let docs = InputPollOption::new("Docs").media(InputPollMedia::link("https://core.telegram.org"));
    let nothing = InputPollOption::new("Nothing");
    client.send_poll(USER, "Read what?", [docs, nothing]).await.unwrap();

    let body = stub.next().await.body;
    let media = &body["options"][0]["media"];
    assert_eq!(media["type"], json!("link"), "{body}");
    assert_eq!(media["url"], json!("https://core.telegram.org"));
}

/// A forward into a forum topic names the topic as `message_thread_id`, and adds no reply parameters, which
/// `forwardMessage` has none of.
#[tokio::test]
async fn a_forward_to_a_topic_names_the_topic() {
    let answer = Arc::new(|call: &Call| -> Option<Result<Value, Value>> {
        (call.method == "forwardMessage").then(|| Ok(message(60, &call.body)))
    });
    let mut stub = Stub::with(vec![Vec::new()], answer).await;
    let client = stub.client("bot_api_spec_send").await;

    client.forward_messages(CHANNEL, GROUP, &[3]).message_thread_id(9).await.unwrap();
    let body = stub.next().await.body;
    assert_eq!(body["message_thread_id"], json!(9));
    assert!(body.get("reply_parameters").is_none(), "{body}");
}

/// A draft names its topic and keeps the stop flags the caller set.
#[tokio::test]
async fn a_draft_keeps_its_topic_and_stop_flags() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_send").await;

    client.send_message_draft(CHANNEL, 5, "partial").message_thread_id(3).keep_on_stop().await.unwrap();
    let body = stub.next().await.body;
    assert_eq!(body["message_thread_id"], json!(3));
    assert_eq!(body["keep_on_stop"], json!(true));
    assert!(body.get("can_stop").is_none(), "{body}");
}

/// A send through a business connection names it, media sends included.
#[tokio::test]
async fn a_business_send_names_the_connection() {
    let answer = Arc::new(|call: &Call| -> Option<Result<Value, Value>> {
        (call.method == "getBusinessConnection").then(|| {
            Ok(json!({
                "id": call.body["business_connection_id"],
                "user": { "id": USER, "is_bot": false, "first_name": "Ann" },
                "user_chat_id": USER,
                "date": 1,
                "is_enabled": true,
            }))
        })
    });
    let mut stub = Stub::with(vec![Vec::new()], answer).await;
    let client = stub.client("bot_api_spec_send").await;

    client.send_location(USER, 1.0, 2.0).business_connection_id("biz").await.unwrap();
    let call = stub.next_where(|call| call.method == "sendLocation").await;
    assert_eq!(call.body["business_connection_id"], json!("biz"));
}

/// An ephemeral message goes out as `sendMessage` with `ephemeral_message_parameters`, as the Bot API takes it.
#[tokio::test]
async fn an_ephemeral_send_goes_out_as_a_send_message() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_send").await;

    client.send_ephemeral_message(GROUP, USER, "only you").await.unwrap();

    let call = stub.next().await;
    assert_eq!(call.method, "sendMessage");
    assert_eq!(call.body["chat_id"], json!(GROUP));
    assert_eq!(call.body["text"], json!("only you"));
    assert_eq!(call.body["ephemeral_message_parameters"], json!({ "receiver_user_id": USER }));
}

/// A rich ephemeral message goes out as `sendRichMessage`, which takes `rich_message` and has no `text` field, unlike
/// `sendMessage` (https://core.telegram.org/bots/api#sendrichmessage).
#[tokio::test]
async fn an_ephemeral_rich_send_goes_out_as_a_send_rich_message() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_send").await;

    client.send_ephemeral_message(GROUP, USER, InputRichMessage::html("<b>hi</b>")).await.unwrap();

    let call = stub.next().await;
    assert_eq!(call.method, "sendRichMessage");
    assert_eq!(call.body["rich_message"], json!({ "html": "<b>hi</b>" }));
    assert!(call.body.get("text").is_none(), "{:?}", call.body);
    assert_eq!(call.body["ephemeral_message_parameters"], json!({ "receiver_user_id": USER }));
}

/// Clearing a user's emoji status names it with an empty custom emoji id, the Bot API's way to remove it.
#[tokio::test]
async fn clearing_an_emoji_status_sends_an_empty_id() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_send").await;

    client.set_user_emoji_status(USER).await.unwrap();
    let body = stub.next().await.body;
    assert_eq!(body["emoji_status_custom_emoji_id"], json!(""), "{body}");
}
