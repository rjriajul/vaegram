//! The bot's own settings, answers, stickers and business accounts in Bot API mode, checked field by field against
//! `tools/botapi/spec.json` (Bot API 10.5) through a local stub. A test that fails today states the spec's shape and
//! is named after it.
#![cfg(feature = "bot-api")]

mod bot_api_stub;

use std::sync::Arc;

use serde_json::{Value, json};
use vaegram::enums::{MaskPointType, StickerType};
use vaegram::types::{
    AcceptedGiftTypes, BotCommand, BotCommandScope, ChatPrivileges, InlineQueryResult, InlineQueryResultArticle,
    InlineQueryResultAudio, InlineQueryResultDocument, InlineQueryResultGif, InlineQueryResultMpeg4Gif,
    InlineQueryResultPhoto, InlineQueryResultVideo, InlineQueryResultsButton, InputSticker, MaskPosition, MenuButton,
    Upload,
};

use bot_api_stub::{BOT, Call, Stub, number};

/// A user.
const USER: i64 = 7;
/// A basic group, Bot API style.
const GROUP: i64 = -42;
/// A supergroup, Bot API style.
const CHANNEL: i64 = -1_000_000_000_123;
/// A business connection.
const CONNECTION: &str = "conn";
/// A sticker set as a bot names it.
const SET: &str = "pack_by_spec_bot";
/// A document file id as the Bot API gives it out, decodable by the client.
const DOCUMENT: &str = "BQACAgQAAxkBAAIENGfeY4AfRquwTL2LpDrzqvFMVNt_AAL6C87kooIPtf__________HgQ";

/// The answers a test doesn't give itself: a bot's full info, its names and commands, a sticker set with a
/// thumbnail, a file for `uploadStickerFile`, a business connection, and a saved prepared message. The stub's own
/// answer covers the rest.
fn answers(call: &Call) -> Option<Result<Value, Value>> {
    Some(Ok(match call.method.as_str() {
        "getMe" => json!({
            "id": BOT,
            "is_bot": true,
            "first_name": "Spec bot",
            "username": "spec_bot",
            "active_usernames": ["spec_bot"],
            "inline_query_placeholder": "Search",
            "can_join_groups": true,
            "can_read_all_group_messages": true,
            "supports_guest_queries": true,
            "supports_inline_queries": true,
            "needs_inline_query_location": false,
            "can_connect_to_business": true,
            "has_main_web_app": true,
            "has_topics_enabled": true,
            "allows_users_to_create_topics": true,
            "has_topic_sidebar": true,
            "can_manage_bots": true,
            "supports_join_request_queries": true,
        }),
        "getMyName" => json!({ "name": "Spec bot" }),
        "getMyDescription" => json!({ "description": "Long description" }),
        "getMyShortDescription" => json!({ "short_description": "Short one" }),
        "getMyCommands" => json!([
            { "command": "start", "description": "Start the bot" },
            { "command": "vip", "description": "For members only", "is_ephemeral": true },
        ]),
        "getChatMenuButton" => json!({ "type": "commands" }),
        "getMyDefaultAdministratorRights" => json!({ "is_anonymous": false, "can_manage_chat": false }),
        "getBusinessConnection" => json!({
            "id": CONNECTION,
            "user": { "id": USER, "is_bot": false, "first_name": "Ann" },
            "user_chat_id": USER,
            "date": 1_700_000_000,
            "rights": {
                "can_reply": true,
                "can_read_messages": true,
                "can_delete_sent_messages": false,
                "can_delete_all_messages": true,
                "can_edit_name": true,
                "can_edit_bio": false,
                "can_edit_profile_photo": true,
                "can_edit_username": false,
                "can_change_gift_settings": true,
                "can_view_gifts_and_stars": true,
                "can_convert_gifts_to_stars": false,
                "can_transfer_and_upgrade_gifts": true,
                "can_transfer_stars": false,
                "can_manage_stories": true,
            },
            "is_enabled": true,
        }),
        "getStickerSet" => json!({
            "name": SET,
            "title": "Spec pack",
            "sticker_type": "regular",
            "stickers": [sticker()],
            "thumbnail": { "file_id": DOCUMENT, "file_unique_id": "t", "width": 320, "height": 320, "file_size": 5000 },
        }),
        "uploadStickerFile" => json!({ "file_id": DOCUMENT, "file_unique_id": "u", "file_size": 4 }),
        "savePreparedInlineMessage" => json!({ "id": "prepared", "expiration_date": 1_900_000_000 }),
        _ => return None,
    }))
}

/// A regular sticker as `getStickerSet` lists it.
fn sticker() -> Value {
    json!({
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
    })
}

fn article() -> InlineQueryResult {
    InlineQueryResultArticle::new("Hello", "hello there").into()
}

/// A JSON field a multipart request sent as text, read back as JSON.
fn field(body: &Value, key: &str) -> Value {
    serde_json::from_str(body[key].as_str().unwrap_or_else(|| panic!("{key} as a field"))).unwrap()
}

/// The three calls TL's `GetBotInfo` becomes: `getMyName`, `getMyDescription` and `getMyShortDescription`, each
/// with `body`. They go out at once, so they arrive in any order
/// (`src/bot_api/bridge/bots/settings.rs:249`: "this makes three calls, at once").
async fn bot_info_calls(stub: &mut Stub, body: Value) {
    let mut seen: Vec<(String, Value)> = Vec::with_capacity(3);
    for _ in 0..3 {
        let call = stub.next().await;
        assert!(call.method.starts_with("getMy"), "{}", call.method);
        seen.push((call.method, call.body));
    }
    seen.sort_by(|a, b| a.0.cmp(&b.0));
    let expected: Vec<(String, Value)> = ["getMyDescription", "getMyName", "getMyShortDescription"]
        .into_iter()
        .map(|method| (method.to_owned(), body.clone()))
        .collect();
    assert_eq!(seen, expected);
}

/// Every one of the seven `BotCommandScope` kinds goes out as its Bot API object, with the chat id in Bot API form
/// and the chat member's user id as a plain integer (https://core.telegram.org/bots/api#botcommandscope).
#[tokio::test]
async fn every_command_scope_goes_out_in_its_bot_api_form() {
    let mut stub = Stub::with(Vec::new(), Arc::new(answers)).await;
    let client = stub.client("bot_api_spec_bots").await;

    let scopes = [
        (BotCommandScope::Default, json!({ "type": "default" })),
        (BotCommandScope::AllPrivateChats, json!({ "type": "all_private_chats" })),
        (BotCommandScope::AllGroupChats, json!({ "type": "all_group_chats" })),
        (BotCommandScope::AllChatAdministrators, json!({ "type": "all_chat_administrators" })),
        (BotCommandScope::Chat(USER.into()), json!({ "type": "chat", "chat_id": USER })),
        (BotCommandScope::Chat(CHANNEL.into()), json!({ "type": "chat", "chat_id": CHANNEL })),
        (BotCommandScope::ChatAdministrators(GROUP.into()), json!({ "type": "chat_administrators", "chat_id": GROUP })),
        (
            BotCommandScope::ChatMember { chat_id: GROUP.into(), user_id: USER.into() },
            json!({ "type": "chat_member", "chat_id": GROUP, "user_id": USER }),
        ),
    ];
    for (scope, expected) in scopes {
        client.set_bot_commands([BotCommand::new("start", "Start the bot")]).scope(scope).await.unwrap();
        let call = stub.next().await;
        assert_eq!(call.method, "setMyCommands");
        assert_eq!(call.body["scope"], expected, "{}", call.body);
    }
}

/// `getMyCommands` and `deleteMyCommands` take the same scope and language, and an ephemeral command comes back as
/// one (`BotCommand.is_ephemeral`, https://core.telegram.org/bots/api#botcommand).
#[tokio::test]
async fn commands_keep_their_scope_language_and_ephemeral_flag() {
    let mut stub = Stub::with(Vec::new(), Arc::new(answers)).await;
    let client = stub.client("bot_api_spec_bots").await;

    let commands = client
        .get_bot_commands()
        .scope(BotCommandScope::ChatAdministrators(CHANNEL.into()))
        .language_code("de")
        .await
        .unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "getMyCommands");
    let expected = json!({ "scope": { "type": "chat_administrators", "chat_id": CHANNEL }, "language_code": "de" });
    assert_eq!(call.body, expected);
    let got: Vec<(String, bool)> = commands.iter().map(|c| (c.command.clone(), c.is_ephemeral)).collect();
    assert_eq!(got, [("start".to_owned(), false), ("vip".to_owned(), true)]);

    client
        .delete_bot_commands()
        .scope(BotCommandScope::ChatMember { chat_id: GROUP.into(), user_id: USER.into() })
        .language_code("ru")
        .await
        .unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "deleteMyCommands");
    let expected = json!({
        "scope": { "type": "chat_member", "chat_id": GROUP, "user_id": USER },
        "language_code": "ru",
    });
    assert_eq!(call.body, expected);
}

/// `getMe` answers a `BotFullInfo` in 10.5, whose flags the friendly `User` exposes for bots
/// (https://core.telegram.org/bots/api#botfullinfo): all of them must survive the bridge.
#[tokio::test]
async fn get_me_reads_every_capability_of_the_bot_full_info() {
    let stub = Stub::with(Vec::new(), Arc::new(answers)).await;
    let client = stub.client("bot_api_spec_bots").await;

    let me = client.get_me().await.unwrap();
    assert_eq!((me.id, me.is_bot, me.username.as_deref()), (BOT, true, Some("spec_bot")));
    assert_eq!(me.first_name, "Spec bot");
    assert_eq!(me.inline_query_placeholder.as_deref(), Some("Search"));
    assert!(
        me.usernames.iter().any(|u| u.username == "spec_bot" && u.is_active),
        "getMe's active_usernames were lost: {:?}",
        me.usernames
    );
    let capabilities = [
        ("can_join_groups", me.can_join_groups),
        ("can_read_all_group_messages", me.can_read_all_group_messages),
        ("supports_guest_queries", me.supports_guest_queries),
        ("supports_join_request_queries", me.supports_join_request_queries),
        ("supports_inline_queries", me.supports_inline_queries),
        ("can_connect_to_business", me.can_connect_to_business),
        ("has_main_web_app", me.has_main_web_app),
        ("has_topics_enabled", me.has_topics_enabled),
        ("allows_users_to_create_topics", me.allows_users_to_create_topics),
        ("has_topics_sidebar", me.has_topics_sidebar),
        ("can_manage_bots", me.can_manage_bots),
    ];
    let lost: Vec<&str> = capabilities.iter().filter(|(_, on)| !on).map(|(name, _)| *name).collect();
    assert!(lost.is_empty(), "getMe's BotFullInfo lost these capabilities: {lost:?}");
}

/// The name and both descriptions go out under the Bot API's own method and field names, with a language when one
/// is set, and come back the same way (https://core.telegram.org/bots/api#setmyname).
#[tokio::test]
async fn names_and_descriptions_are_set_and_read_per_language() {
    let mut stub = Stub::with(Vec::new(), Arc::new(answers)).await;
    let client = stub.client("bot_api_spec_bots").await;

    client.set_bot_name("Spec bot").language_code("de").await.unwrap();
    assert_eq!(stub.next().await.body, json!({ "name": "Spec bot", "language_code": "de" }));
    client.set_bot_description("Long description").language_code("de").await.unwrap();
    assert_eq!(stub.next().await.body, json!({ "description": "Long description", "language_code": "de" }));
    client.set_bot_short_description("Short one").language_code("de").await.unwrap();
    assert_eq!(stub.next().await.body, json!({ "short_description": "Short one", "language_code": "de" }));

    // Each getter reads TL's `GetBotInfo`, so each is three Bot API calls: the name and both descriptions.
    assert_eq!(client.get_bot_name().language_code("de").await.unwrap(), "Spec bot");
    bot_info_calls(&mut stub, json!({ "language_code": "de" })).await;
    assert_eq!(client.get_bot_description().await.unwrap(), "Long description");
    bot_info_calls(&mut stub, json!({})).await;
    assert_eq!(client.get_bot_short_description().await.unwrap(), "Short one");
    bot_info_calls(&mut stub, json!({})).await;
}

/// A menu button round-trips: the three kinds, with a chat id only for one chat
/// (https://core.telegram.org/bots/api#menubutton).
#[tokio::test]
async fn a_menu_button_round_trips_through_its_bot_api_form() {
    let mut stub = Stub::with(Vec::new(), Arc::new(answers)).await;
    let client = stub.client("bot_api_spec_bots").await;

    client.set_chat_menu_button(None, MenuButton::Commands).await.unwrap();
    assert_eq!(stub.next().await.body, json!({ "menu_button": { "type": "commands" } }));
    client.set_chat_menu_button(Some(USER.into()), MenuButton::Default).await.unwrap();
    assert_eq!(stub.next().await.body, json!({ "chat_id": USER, "menu_button": { "type": "default" } }));
    let app = MenuButton::web_app("Open", "https://example.com/app");
    client.set_chat_menu_button(Some(USER.into()), app).await.unwrap();
    let call = stub.next().await;
    let expected = json!({ "type": "web_app", "text": "Open", "web_app": { "url": "https://example.com/app" } });
    assert_eq!((&call.body["chat_id"], &call.body["menu_button"]), (&json!(USER), &expected));

    assert_eq!(client.get_chat_menu_button(None).await.unwrap(), MenuButton::Commands);
    assert_eq!(stub.next().await.body, json!({}));
    assert_eq!(client.get_chat_menu_button(Some(USER.into())).await.unwrap(), MenuButton::Commands);
    assert_eq!(stub.next().await.body, json!({ "chat_id": USER }));
}

/// The default administrator rights the bot asks for in groups are sent for groups, with every right named
/// (https://core.telegram.org/bots/api#setmydefaultadministratorrights).
#[tokio::test]
async fn default_administrator_rights_go_out_for_groups() {
    let mut stub = Stub::with(Vec::new(), Arc::new(answers)).await;
    let client = stub.client("bot_api_spec_bots").await;

    let privileges = ChatPrivileges::new().can_manage_chat(true).can_delete_messages(true);
    client.set_bot_default_privileges(&privileges, false).await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "setMyDefaultAdministratorRights");
    assert_eq!(call.body["for_channels"], json!(false));
    let rights = &call.body["rights"];
    let flags = (&rights["can_manage_chat"], &rights["can_delete_messages"], &rights["can_promote_members"]);
    assert_eq!(flags, (&json!(true), &json!(true), &json!(false)), "{}", call.body);
}

/// Rights Telegram reports as all off read back as none, as Telegram leaves them out when the bot set none
/// (https://core.telegram.org/bots/api#getmydefaultadministratorrights).
#[tokio::test]
async fn no_default_administrator_rights_read_back_as_none() {
    let mut stub = Stub::with(Vec::new(), Arc::new(answers)).await;
    let client = stub.client("bot_api_spec_bots").await;

    assert!(client.get_bot_default_privileges(false).await.unwrap().is_none());
    let call = stub.next().await;
    assert_eq!(call.method, "getMyDefaultAdministratorRights");
    assert_eq!(call.body, json!({ "for_channels": false }));
}

/// A callback answer carries `show_alert`, `url` and `cache_time` under the Bot API's names, and leaves an unset
/// flag out, which the Bot API reads as false (https://core.telegram.org/bots/api#answercallbackquery).
#[tokio::test]
async fn a_callback_answer_carries_its_alert_url_and_cache_time() {
    let mut stub = Stub::with(Vec::new(), Arc::new(answers)).await;
    let client = stub.client("bot_api_spec_bots").await;

    client.answer_callback_query(5).text("Saved").alert().url("https://t.me/example").cache_time(30).await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "answerCallbackQuery");
    let expected = json!({
        "callback_query_id": "5",
        "text": "Saved",
        "show_alert": true,
        "url": "https://t.me/example",
        "cache_time": 30,
    });
    assert_eq!(call.body, expected);

    client.answer_callback_query(6).await.unwrap();
    assert_eq!(stub.next().await.body, json!({ "callback_query_id": "6" }));
}

/// Every web inline result kind reaches the Bot API with the fields its type requires
/// (https://core.telegram.org/bots/api#inlinequeryresult).
#[tokio::test]
async fn every_web_inline_result_carries_the_fields_the_bot_api_requires() {
    let mut stub = Stub::with(Vec::new(), Arc::new(answers)).await;
    let client = stub.client("bot_api_spec_bots").await;

    let results: Vec<InlineQueryResult> = vec![
        article(),
        InlineQueryResultPhoto::new("https://example.com/p.jpg", "https://example.com/p-thumb.jpg").into(),
        InlineQueryResultGif::new("https://example.com/a.gif", "https://example.com/a-thumb.jpg").into(),
        InlineQueryResultMpeg4Gif::new("https://example.com/a.mp4", "https://example.com/m-thumb.jpg").into(),
        InlineQueryResultVideo::new("https://example.com/v.mp4", "https://example.com/v-thumb.jpg", "Clip").into(),
        InlineQueryResultAudio::new("https://example.com/a.mp3", "Song").into(),
        InlineQueryResultDocument::new("https://example.com/f.zip", "Archive").into(),
    ];
    client.answer_inline_query(3, results).await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "answerInlineQuery");
    let results = call.body["results"].as_array().expect("results").clone();
    assert_eq!(results.len(), 7, "{}", call.body);
    assert!(results.iter().all(|r| r["id"].as_str().is_some_and(|id| !id.is_empty())));

    assert_eq!(results[0]["type"], json!("article"));
    assert_eq!(results[0]["title"], json!("Hello"));
    assert_eq!(results[0]["input_message_content"]["message_text"], json!("hello there"));

    let photo = (&results[1]["type"], &results[1]["photo_url"], &results[1]["thumbnail_url"]);
    assert_eq!(
        photo,
        (&json!("photo"), &json!("https://example.com/p.jpg"), &json!("https://example.com/p-thumb.jpg"))
    );
    let gif = (&results[2]["type"], &results[2]["gif_url"], &results[2]["thumbnail_url"]);
    assert_eq!(gif, (&json!("gif"), &json!("https://example.com/a.gif"), &json!("https://example.com/a-thumb.jpg")));
    let mpeg4 = (&results[3]["type"], &results[3]["mpeg4_url"], &results[3]["thumbnail_url"]);
    assert_eq!(
        mpeg4,
        (&json!("mpeg4_gif"), &json!("https://example.com/a.mp4"), &json!("https://example.com/m-thumb.jpg"))
    );
    let video = (
        &results[4]["type"],
        &results[4]["video_url"],
        &results[4]["mime_type"],
        &results[4]["thumbnail_url"],
        &results[4]["title"],
    );
    assert_eq!(
        video,
        (
            &json!("video"),
            &json!("https://example.com/v.mp4"),
            &json!("video/mp4"),
            &json!("https://example.com/v-thumb.jpg"),
            &json!("Clip"),
        )
    );
    let audio = (&results[5]["type"], &results[5]["audio_url"], &results[5]["title"]);
    assert_eq!(audio, (&json!("audio"), &json!("https://example.com/a.mp3"), &json!("Song")));
    let document = (&results[6]["type"], &results[6]["document_url"], &results[6]["mime_type"], &results[6]["title"]);
    assert_eq!(
        document,
        (&json!("document"), &json!("https://example.com/f.zip"), &json!("application/zip"), &json!("Archive"))
    );
}

/// An inline answer carries its button, offset, personal flag and cache time
/// (https://core.telegram.org/bots/api#answerinlinequery).
#[tokio::test]
async fn an_inline_answer_carries_its_button_offset_and_personal_flag() {
    let mut stub = Stub::with(Vec::new(), Arc::new(answers)).await;
    let client = stub.client("bot_api_spec_bots").await;

    client
        .answer_inline_query(4, [article()])
        .button(InlineQueryResultsButton::start("Connect", "tok"))
        .next_offset("2")
        .personal()
        .cache_time(60)
        .await
        .unwrap();
    let call = stub.next().await;
    assert_eq!(call.body["inline_query_id"], json!("4"));
    assert_eq!(call.body["button"], json!({ "text": "Connect", "start_parameter": "tok" }));
    let flags = (&call.body["next_offset"], &call.body["is_personal"], &call.body["cache_time"]);
    assert_eq!(flags, (&json!("2"), &json!(true), &json!(60)), "{}", call.body);

    client
        .answer_inline_query(5, [article()])
        .button(InlineQueryResultsButton::web_app("Open", "https://example.com/app"))
        .await
        .unwrap();
    let call = stub.next().await;
    assert_eq!(call.body["button"], json!({ "text": "Open", "web_app": { "url": "https://example.com/app" } }));
    assert_eq!(call.body["cache_time"], json!(300));
    assert!(call.body.get("next_offset").is_none(), "{}", call.body);
}

/// A sticker set carries its own thumbnail, which `StickerSet.thumbnail` reads
/// (https://core.telegram.org/bots/api#stickerset).
#[tokio::test]
async fn a_sticker_set_keeps_its_own_thumbnail() {
    let stub = Stub::with(Vec::new(), Arc::new(answers)).await;
    let client = stub.client("bot_api_spec_bots").await;

    let set = client.get_sticker_set(SET).await.unwrap();
    assert_eq!((set.name.as_str(), set.title.as_str()), (SET, "Spec pack"));
    let thumbnail = set.thumbnail.expect("the set's thumbnail from getStickerSet");
    assert_eq!(thumbnail.file_size, Some(5000));
}

/// `uploadStickerFile` names the format its `sticker_format` field takes: `static`, `animated` or `video`
/// (https://core.telegram.org/bots/api#uploadstickerfile).
#[tokio::test]
async fn upload_sticker_file_names_the_format_of_the_file() {
    let mut stub = Stub::with(Vec::new(), Arc::new(answers)).await;
    let client = stub.client("bot_api_spec_bots").await;

    for (name, format) in [("a.tgs", "animated"), ("a.webm", "video"), ("a.webp", "static")] {
        client.upload_sticker_file(USER, Upload::bytes(name, b"bytes")).await.unwrap();
        let call = stub.next().await;
        assert_eq!(call.method, "uploadStickerFile");
        assert_eq!(number(&call.body["user_id"]), USER);
        assert_eq!(call.body["sticker_format"], json!(format), "{name}");
        assert_eq!((call.files[0].field.as_str(), call.files[0].filename.as_str()), ("sticker", name));
    }
}

/// A mask set sends its type, the repaint flag and each sticker's mask position and keywords as `InputSticker`
/// fields (https://core.telegram.org/bots/api#inputsticker).
#[tokio::test]
async fn a_mask_set_sends_its_type_and_each_stickers_mask_position() {
    let mut stub = Stub::with(Vec::new(), Arc::new(answers)).await;
    let client = stub.client("bot_api_spec_bots").await;

    let sticker = InputSticker::new(Upload::bytes("mask.webp", b"webp"), "😀")
        .mask_position(MaskPosition::new(MaskPointType::Eyes, 0.5, -0.25, 1.0))
        .keywords(["face", "eyes"]);
    client
        .create_new_sticker_set(USER, SET, "Masks", [sticker])
        .sticker_type(StickerType::Mask)
        .needs_repainting()
        .await
        .unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "createNewStickerSet");
    assert_eq!(number(&call.body["user_id"]), USER);
    assert_eq!(call.body["name"], json!(SET));
    assert_eq!(call.body["sticker_type"], json!("mask"));
    assert_eq!(call.body["needs_repainting"], json!("true"));
    let expected = json!([{
        "sticker": "attach://file0",
        "format": "static",
        "emoji_list": ["😀"],
        "keywords": ["face", "eyes"],
        "mask_position": { "point": "eyes", "x_shift": 0.5, "y_shift": -0.25, "scale": 1.0 },
    }]);
    assert_eq!(field(&call.body, "stickers"), expected);
}

/// A business connection keeps every right of `BusinessBotRights`
/// (https://core.telegram.org/bots/api#businessbotrights).
#[tokio::test]
async fn a_business_connection_keeps_every_right() {
    let stub = Stub::with(Vec::new(), Arc::new(answers)).await;
    let client = stub.client("bot_api_spec_bots").await;

    let connection = client.get_business_connection(CONNECTION).await.unwrap();
    assert_eq!((connection.id.as_str(), connection.user.id, connection.is_enabled), (CONNECTION, USER, true));
    let r = connection.rights;
    let naming = (r.can_reply, r.can_read_messages, r.can_delete_sent_messages, r.can_delete_all_messages);
    assert_eq!(naming, (true, true, false, true));
    let editing = (r.can_edit_name, r.can_edit_bio, r.can_edit_profile_photo, r.can_edit_username);
    assert_eq!(editing, (true, false, true, false));
    let gifts = (r.can_change_gift_settings, r.can_view_gifts_and_stars, r.can_convert_gifts_to_stars);
    assert_eq!(gifts, (true, true, false));
    let stars = (r.can_transfer_and_upgrade_gifts, r.can_transfer_stars, r.can_manage_stories);
    assert_eq!(stars, (true, false, true));
}

/// The gift settings send each accepted kind as `AcceptedGiftTypes` names it, and the refused ones as false
/// (https://core.telegram.org/bots/api#acceptedgifttypes).
#[tokio::test]
async fn business_gift_settings_send_the_accepted_kinds() {
    let mut stub = Stub::with(Vec::new(), Arc::new(answers)).await;
    let client = stub.client("bot_api_spec_bots").await;

    client
        .set_business_account_gift_settings(CONNECTION)
        .accepted_gift_types(AcceptedGiftTypes::new().limited_gifts(false).unique_gifts(false))
        .await
        .unwrap();
    let call = stub.next_where(|call| call.method == "setBusinessAccountGiftSettings").await;
    assert_eq!(call.body["business_connection_id"], json!(CONNECTION));
    let expected = json!({
        "unlimited_gifts": true,
        "limited_gifts": false,
        "unique_gifts": false,
        "premium_subscription": true,
        "gifts_from_channels": true,
    });
    assert_eq!(call.body["accepted_gift_types"], expected);
}

/// A prepared message with no `allow_*` option can go to every chat type, which the Bot API spells as all four
/// allow flags (https://core.telegram.org/bots/api#savepreparedinlinemessage).
#[tokio::test]
async fn a_prepared_message_with_no_allowed_chat_type_allows_them_all() {
    let mut stub = Stub::with(Vec::new(), Arc::new(answers)).await;
    let client = stub.client("bot_api_spec_bots").await;

    client.save_prepared_inline_message(USER, article()).await.unwrap();
    let call = stub.next_where(|call| call.method == "savePreparedInlineMessage").await;
    for key in ["allow_user_chats", "allow_bot_chats", "allow_group_chats", "allow_channel_chats"] {
        assert_eq!(call.body[key], json!(true), "{key} of {}", call.body);
    }
}
