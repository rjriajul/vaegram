//! Chat mappings of a client in Bot API mode, checked against `tools/botapi/spec.json` by the local HTTP stub:
//! bans, restrictions, administrator rights and titles, member reads, invite links, chat settings and forum topics.
//! Each row checks the method, the fields and the values Telegram expects; a test that fails today states what the
//! spec says and is named after it.
#![cfg(feature = "bot-api")]

mod bot_api_stub;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use vaegram::Error;
use vaegram::bot_api::Unsupported;
use vaegram::enums::ChatMemberStatus;
use vaegram::types::{ChatPermissions, ChatPrivileges, Upload};

use bot_api_stub::{Answer, Call, Stub, number};

/// The bot's own user id, as `getMe` answers it.
const BOT: i64 = 99;
const USER: i64 = 7;
/// Users `getChatMember` answers one at a time: one who left, one who is restricted but out, one with a paid
/// membership that ends.
const LEFT: i64 = 8;
const LEFT_RESTRICTED: i64 = 9;
const TEMPORARY: i64 = 10;
/// The owner and one other bot administrator.
const OWNER: i64 = 1;
const OTHER_BOT: i64 = 55;
/// A basic group and a supergroup, Bot API style.
const GROUP: i64 = -42;
const CHANNEL: i64 = -1_000_000_000_123;
const LINK: &str = "https://t.me/+abc";
const EMOJI: i64 = 5_312_536_423_851_630_001;
/// One of the six topic icon colours the spec allows, 0x6FB9F0.
const BLUE: i32 = 0x6FB9F0;

/// `promoteChatMember`'s optional fields, as `tools/botapi/spec.json` lists them.
const ADMIN_RIGHTS: [&str; 18] = [
    "is_anonymous",
    "can_manage_chat",
    "can_delete_messages",
    "can_manage_video_chats",
    "can_restrict_members",
    "can_promote_members",
    "can_change_info",
    "can_invite_users",
    "can_post_stories",
    "can_edit_stories",
    "can_delete_stories",
    "can_post_messages",
    "can_edit_messages",
    "can_pin_messages",
    "can_manage_topics",
    "can_manage_direct_messages",
    "can_manage_tags",
    "can_send_welcome_messages",
];

/// The fields of the Bot API's `ChatPermissions`, which `restrictChatMember` and `setChatPermissions` carry.
const PERMISSIONS: [&str; 16] = [
    "can_send_messages",
    "can_send_audios",
    "can_send_documents",
    "can_send_photos",
    "can_send_videos",
    "can_send_video_notes",
    "can_send_voice_notes",
    "can_send_polls",
    "can_send_other_messages",
    "can_add_web_page_previews",
    "can_react_to_messages",
    "can_edit_tag",
    "can_change_info",
    "can_invite_users",
    "can_pin_messages",
    "can_manage_topics",
];

/// The permissions a restriction grants in the test that checks them field by field.
const ALLOWED: [&str; 4] = ["can_send_messages", "can_react_to_messages", "can_edit_tag", "can_manage_topics"];

fn user(id: i64, is_bot: bool) -> Value {
    let first_name = if is_bot { "Bot" } else { "Ann" };
    json!({ "id": id, "is_bot": is_bot, "first_name": first_name })
}

fn keys(value: &Value) -> BTreeSet<String> {
    value.as_object().expect("not an object").keys().cloned().collect()
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// The `Unsupported` reason of an error, if it is one.
fn unsupported(error: &Error) -> Option<&'static str> {
    error.downcast_ref::<Unsupported>().map(Unsupported::what)
}

/// An answer for one Bot API method; anything else falls back to the stub's defaults.
fn answered(method: &'static str, result: Value) -> Answer {
    Arc::new(move |call: &Call| -> Option<Result<Value, Value>> { (call.method == method).then(|| Ok(result.clone())) })
}

/// A `ChatInviteLink` answer for the named invite-link methods, echoing the options the request set.
fn link_answer(methods: &'static [&'static str]) -> Answer {
    Arc::new(move |call: &Call| -> Option<Result<Value, Value>> {
        methods.contains(&call.method.as_str()).then(|| Ok(link(&call.body)))
    })
}

fn link(body: &Value) -> Value {
    json!({
        "invite_link": body["invite_link"].as_str().unwrap_or("https://t.me/+new"),
        "creator": user(BOT, true),
        "creates_join_request": body["creates_join_request"].as_bool().unwrap_or(false),
        "is_primary": false,
        "is_revoked": false,
        "name": body.get("name").cloned(),
        "expire_date": body.get("expire_date").cloned(),
        "member_limit": body.get("member_limit").cloned(),
        "subscription_period": body.get("subscription_period").cloned(),
        "subscription_price": body.get("subscription_price").cloned(),
    })
}

/// A `ForumTopic` answer for `createForumTopic`, echoing the name and icon the request set.
fn topic_answer(id: i64) -> Answer {
    Arc::new(move |call: &Call| -> Option<Result<Value, Value>> {
        (call.method == "createForumTopic").then(|| {
            Ok(json!({
                "message_thread_id": id,
                "name": call.body["name"],
                "icon_color": number(&call.body["icon_color"]),
                "icon_custom_emoji_id": call.body.get("icon_custom_emoji_id").cloned(),
            }))
        })
    })
}

/// A ban with no end date is a ban forever: the field stays out, and a supergroup always clears the history.
#[tokio::test]
async fn a_forever_ban_leaves_out_the_end_date() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_chats").await;

    client.ban_chat_member(CHANNEL, USER).await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "banChatMember");
    assert_eq!((&call.body["chat_id"], &call.body["user_id"]), (&json!(CHANNEL), &json!(USER)));
    assert!(call.body.get("until_date").is_none(), "no until_date means forever");
    assert!(call.body.get("revoke_messages").is_none(), "history is always cleared in a supergroup");
}

/// A timed ban carries the Unix time as it is, and a basic group's removal carries none: it has no ban list.
#[tokio::test]
async fn a_timed_ban_carries_its_unix_time_and_a_group_ignores_it() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_chats").await;

    client.ban_chat_member(CHANNEL, USER).until_date(2_000_000_000).await.unwrap();
    assert_eq!(stub.next().await.body["until_date"], json!(2_000_000_000));

    client.ban_chat_member(GROUP, USER).until_date(2_000_000_000).await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "banChatMember");
    assert_eq!(call.body["chat_id"], json!(GROUP));
    assert!(call.body.get("until_date").is_none(), "a basic group ignores the end date");
}

/// Muting sends the Bot API's `ChatPermissions` object with every permission false, set independently.
#[tokio::test]
async fn a_plain_mute_takes_every_permission() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_chats").await;

    client.restrict_chat_member(CHANNEL, USER, ChatPermissions::default()).await.unwrap();
    let body = stub.next().await.body;
    assert_eq!(body["user_id"], json!(USER));
    assert_eq!(keys(&body["permissions"]), set(&PERMISSIONS));
    assert!(body["permissions"].as_object().unwrap().values().all(|allowed| allowed == &json!(false)));
    assert!(body.get("until_date").is_none(), "no until_date means forever");
    assert_eq!(body["use_independent_chat_permissions"], json!(true));
}

/// Every permission is sent on its own, and a restriction's end is the Unix time it was given.
#[tokio::test]
async fn a_restriction_carries_each_permission_and_its_end() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_chats").await;

    let permissions = ChatPermissions::new()
        .can_send_messages(true)
        .can_react_to_messages(true)
        .can_edit_tag(true)
        .can_manage_topics(true);
    client.restrict_chat_member(CHANNEL, USER, permissions).until_date(2_000_000_000).await.unwrap();
    let body = stub.next().await.body;
    assert_eq!(keys(&body["permissions"]), set(&PERMISSIONS));
    for name in PERMISSIONS {
        let allowed = ALLOWED.contains(&name);
        assert_eq!(body["permissions"][name], json!(allowed), "{name}");
    }
    assert_eq!(body["until_date"], json!(2_000_000_000));
    assert_eq!(body["use_independent_chat_permissions"], json!(true));
}

/// A promotion sends exactly the administrator rights the spec names, each one set.
#[tokio::test]
async fn a_promotion_sends_every_administrator_right_the_spec_names() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_chats").await;

    let privileges = ChatPrivileges::new()
        .can_manage_chat(true)
        .can_delete_messages(true)
        .can_manage_tags(true)
        .can_send_welcome_messages(true);
    client.promote_chat_member(CHANNEL, USER, privileges).await.unwrap();
    let body = stub.next().await.body;
    let mut expected = set(&ADMIN_RIGHTS);
    expected.insert("chat_id".into());
    expected.insert("user_id".into());
    assert_eq!(keys(&body), expected);
    assert_eq!((&body["chat_id"], &body["user_id"]), (&json!(CHANNEL), &json!(USER)));
    for (name, allowed) in [
        ("can_manage_chat", true),
        ("can_delete_messages", true),
        ("can_manage_tags", true),
        ("can_send_welcome_messages", true),
        ("can_promote_members", false),
        ("is_anonymous", false),
    ] {
        assert_eq!(body[name], json!(allowed), "{name}");
    }
}

/// A demotion sends no right and no separate title request.
#[tokio::test]
async fn a_demotion_sends_no_right_and_adds_no_title() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_chats").await;

    client.promote_chat_member(CHANNEL, USER, ChatPrivileges::new()).await.unwrap();
    let body = stub.next().await.body;
    assert!(ADMIN_RIGHTS.iter().all(|name| body[*name] == json!(false)));
    assert!(stub.calls_within(Duration::from_millis(200)).await.is_empty(), "a demotion sets no title");
}

/// A basic group's admin has no separate rights: one flag promotes, and the same flag demotes.
#[tokio::test]
async fn a_basic_groups_admin_has_only_the_manage_chat_right() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_chats").await;

    client.promote_chat_member(GROUP, USER, ChatPrivileges::new().can_delete_messages(true)).await.unwrap();
    let body = stub.next().await.body;
    assert_eq!(keys(&body), set(&["chat_id", "user_id", "can_manage_chat"]));
    assert_eq!((&body["chat_id"], &body["can_manage_chat"]), (&json!(GROUP), &json!(true)));

    client.promote_chat_member(GROUP, USER, ChatPrivileges::new()).await.unwrap();
    assert_eq!(stub.next().await.body["can_manage_chat"], json!(false));
}

/// Members who left read back as left, as restricted but out, and with the end date of a paid membership.
#[tokio::test]
async fn members_read_their_status_and_dates() {
    let missing = json!({ "status": "left", "user": user(LEFT, false) });
    let restricted = json!({
        "status": "restricted", "user": user(LEFT_RESTRICTED, false), "is_member": false,
        "until_date": 2_000_000_000, "can_send_messages": true, "can_send_photos": false,
    });
    let temporary = json!({ "status": "member", "user": user(TEMPORARY, false), "until_date": 1_900_000_000 });
    let answer: Answer = Arc::new(move |call: &Call| -> Option<Result<Value, Value>> {
        (call.method == "getChatMember").then(|| {
            Ok(match number(&call.body["user_id"]) {
                LEFT => missing.clone(),
                LEFT_RESTRICTED => restricted.clone(),
                _ => temporary.clone(),
            })
        })
    });
    let mut stub = Stub::with(vec![Vec::new()], answer).await;
    let client = stub.client("bot_api_spec_chats").await;

    let member = client.get_chat_member(CHANNEL, LEFT).await.unwrap();
    let call = stub.next().await;
    assert_eq!((&call.body["chat_id"], &call.body["user_id"]), (&json!(CHANNEL), &json!(LEFT)));
    assert_eq!((member.user.id, member.status, member.is_member), (LEFT, ChatMemberStatus::Left, false));
    assert_eq!(member.until_date, None);

    let member = client.get_chat_member(CHANNEL, LEFT_RESTRICTED).await.unwrap();
    assert_eq!((member.status, member.is_member), (ChatMemberStatus::Restricted, false));
    assert_eq!(member.until_date, Some(2_000_000_000));
    assert!(member.permissions.is_some_and(|p| p.can_send_messages && !p.can_send_photos));

    let member = client.get_chat_member(CHANNEL, TEMPORARY).await.unwrap();
    assert_eq!((member.status, member.is_member), (ChatMemberStatus::Member, true));
    assert_eq!(member.until_date, Some(1_900_000_000), "a paid membership's end date");
}

/// The owner holds every right plus its own anonymity, and an administrator's rights read back field by field.
#[tokio::test]
async fn administrators_read_their_rights_field_by_field() {
    let answer = answered(
        "getChatAdministrators",
        json!([
            { "status": "creator", "user": user(OWNER, false), "is_anonymous": true, "custom_title": "boss" },
            {
                "status": "administrator", "user": user(USER, false), "can_be_edited": true,
                "is_anonymous": false, "can_manage_chat": true, "can_manage_tags": true,
                "can_send_welcome_messages": true, "can_manage_direct_messages": true,
                "can_post_stories": true, "custom_title": "ops",
            },
        ]),
    );
    let mut stub = Stub::with(vec![Vec::new()], answer).await;
    let client = stub.client("bot_api_spec_chats").await;

    let admins = client.get_chat_administrators(CHANNEL).await.unwrap();
    let read: Vec<_> = admins.iter().map(|m| (m.user.id, m.status)).collect();
    assert_eq!(read, [(OWNER, ChatMemberStatus::Owner), (USER, ChatMemberStatus::Administrator)]);
    let body = stub.next().await.body;
    assert_eq!((&body["chat_id"], &body["return_bots"]), (&json!(CHANNEL), &json!(true)));

    let owner = &admins[0];
    let rights = owner.privileges.unwrap();
    assert_eq!((owner.custom_title.as_deref(), rights.is_anonymous), (Some("boss"), true));
    assert!(rights.can_manage_chat && rights.can_pin_messages && rights.can_manage_tags);
    assert!(rights.can_send_welcome_messages && rights.can_manage_direct_messages);

    let admin = &admins[1];
    let rights = admin.privileges.unwrap();
    assert_eq!((admin.can_be_edited, admin.custom_title.as_deref()), (true, Some("ops")));
    let read = (
        rights.can_manage_tags,
        rights.can_send_welcome_messages,
        rights.can_manage_direct_messages,
        rights.can_post_stories,
    );
    assert_eq!(read, (true, true, true, true));
    assert_eq!((rights.can_promote_members, rights.can_delete_messages), (false, false));
}

/// The Bot API leaves out other bots unless asked, but always keeps the current one.
#[tokio::test]
async fn the_bot_itself_stays_in_the_administrator_list() {
    let answer = answered(
        "getChatAdministrators",
        json!([
            { "status": "creator", "user": user(OWNER, false), "is_anonymous": false },
            { "status": "administrator", "user": user(BOT, true), "can_manage_chat": true },
            { "status": "administrator", "user": user(OTHER_BOT, true), "can_manage_chat": true },
        ]),
    );
    let stub = Stub::with(vec![Vec::new()], answer).await;
    let client = stub.client("bot_api_spec_chats").await;

    let admins = client.get_chat_administrators(CHANNEL).await.unwrap();
    assert_eq!(admins.iter().map(|m| m.user.id).collect::<Vec<_>>(), [OWNER, BOT]);
    let admins = client.get_chat_administrators(CHANNEL).return_bots().await.unwrap();
    assert_eq!(admins.iter().map(|m| m.user.id).collect::<Vec<_>>(), [OWNER, BOT, OTHER_BOT]);
}

/// The member count comes from `getChatMemberCount`, which `getChat` doesn't carry.
#[tokio::test]
async fn the_member_count_comes_from_its_own_method() {
    let mut stub = Stub::with(vec![Vec::new()], answered("getChatMemberCount", json!(42))).await;
    let client = stub.client("bot_api_spec_chats").await;

    assert_eq!(client.get_chat_members_count(CHANNEL).await.unwrap(), 42);
    assert_eq!(stub.next().await.body["chat_id"], json!(CHANNEL));
}

/// A basic group's description and photo name the group by its negated id.
#[tokio::test]
async fn a_basic_groups_settings_keep_the_negated_id() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_chats").await;

    client.set_chat_description(GROUP, "about us").await.unwrap();
    let body = stub.next().await.body;
    assert_eq!((&body["chat_id"], &body["description"]), (&json!(GROUP), &json!("about us")));

    client.set_chat_photo(GROUP, Upload::bytes("photo.jpg", b"jpeg bytes")).await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "setChatPhoto");
    assert_eq!(number(&call.body["chat_id"]), GROUP);
    assert_eq!(call.files.len(), 1);
    assert_eq!((call.files[0].field.as_str(), call.files[0].filename.as_str()), ("photo", "photo.jpg"));
    assert_eq!(call.files[0].data, b"jpeg bytes".to_vec());
}

/// The default permissions of a group are set with every permission on its own.
#[tokio::test]
async fn default_permissions_are_set_independently() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_chats").await;

    client.set_chat_permissions(GROUP, ChatPermissions::new().can_send_messages(true)).await.unwrap();
    let body = stub.next().await.body;
    assert_eq!(body["chat_id"], json!(GROUP));
    assert_eq!(keys(&body["permissions"]), set(&PERMISSIONS));
    assert_eq!(body["permissions"]["can_send_messages"], json!(true));
    for name in PERMISSIONS {
        if name != "can_send_messages" {
            assert_eq!(body["permissions"][name], json!(false), "{name}");
        }
    }
    assert_eq!(body["use_independent_chat_permissions"], json!(true));
}

/// A link with nothing set is a new additional link, not the chat's re-exported primary one.
#[tokio::test]
async fn an_invite_link_names_its_chat_and_only_what_was_set() {
    let mut stub = Stub::with(vec![Vec::new()], link_answer(&["createChatInviteLink"])).await;
    let client = stub.client("bot_api_spec_chats").await;

    let link = client.create_chat_invite_link(CHANNEL).await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "createChatInviteLink");
    assert_eq!(keys(&call.body), set(&["chat_id"]));
    assert_eq!((link.invite_link.as_str(), link.creator.id), ("https://t.me/+new", BOT));

    let link = client.create_chat_invite_link(GROUP).name("g").await.unwrap();
    let call = stub.next().await;
    assert_eq!((&call.body["chat_id"], &call.body["name"]), (&json!(GROUP), &json!("g")));
    assert_eq!(link.name.as_deref(), Some("g"));
}

/// Approval and a member limit edit the link through their own fields, and nothing else goes.
#[tokio::test]
async fn an_edited_link_can_require_approval() {
    let mut stub = Stub::with(vec![Vec::new()], link_answer(&["editChatInviteLink"])).await;
    let client = stub.client("bot_api_spec_chats").await;

    let link = client.edit_chat_invite_link(CHANNEL, LINK).creates_join_request(true).await.unwrap();
    let body = stub.next().await.body;
    assert_eq!(keys(&body), set(&["chat_id", "invite_link", "creates_join_request"]));
    assert_eq!((&body["invite_link"], &body["creates_join_request"]), (&json!(LINK), &json!(true)));
    assert!(link.creates_join_request);
}

/// A subscription link carries its name, period and Star price, and no expiry or member limit.
#[tokio::test]
async fn a_subscription_link_carries_its_name_and_price() {
    let mut stub = Stub::with(vec![Vec::new()], link_answer(&["createChatSubscriptionInviteLink"])).await;
    let client = stub.client("bot_api_spec_chats").await;

    let link = client.create_chat_subscription_invite_link(CHANNEL, 2_592_000, 50).name("paid").await.unwrap();
    let body = stub.next().await.body;
    assert_eq!(keys(&body), set(&["chat_id", "name", "subscription_period", "subscription_price"]));
    assert_eq!((number(&body["subscription_period"]), number(&body["subscription_price"])), (2_592_000, 50));
    assert_eq!((link.subscription_period, link.subscription_price), (Some(2_592_000), Some(50)));
}

/// A topic's icon is optional, and when set it goes out as an RGB number and the emoji id as a string.
#[tokio::test]
async fn a_topics_icon_fields_are_optional_and_rgb() {
    let mut stub = Stub::with(vec![Vec::new()], topic_answer(5)).await;
    let client = stub.client("bot_api_spec_chats").await;

    let topic = client.create_forum_topic(CHANNEL, "News").await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "createForumTopic");
    assert_eq!(keys(&call.body), set(&["chat_id", "name"]));
    assert_eq!((topic.id, topic.title.as_str(), topic.icon_emoji_id), (5, "News", None));

    let topic = client.create_forum_topic(CHANNEL, "News").icon_color(BLUE).icon_emoji_id(EMOJI).await.unwrap();
    let body = stub.next().await.body;
    assert_eq!((number(&body["icon_color"]), &body["icon_custom_emoji_id"]), (7_322_096, &json!(EMOJI.to_string())));
    assert_eq!((topic.icon_color, topic.icon_emoji_id), (7_322_096, Some(EMOJI)));
}

/// The Bot API creates topics in a private chat too, naming the user's id as it is.
#[tokio::test]
async fn a_private_chat_can_have_a_topic() {
    let mut stub = Stub::with(vec![Vec::new()], topic_answer(6)).await;
    let client = stub.client("bot_api_spec_chats").await;

    let topic = client.create_forum_topic(USER, "Notes").await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "createForumTopic");
    assert_eq!((&call.body["chat_id"], &call.body["name"]), (&json!(USER), &json!("Notes")));
    assert_eq!((topic.id, topic.title.as_str()), (6, "Notes"));
}

/// Thread id 1 is the General topic, which is edited by a method of its own that names no thread.
#[tokio::test]
async fn the_general_topic_is_edited_by_its_own_method() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_chats").await;

    client.edit_forum_topic(CHANNEL, 1).title("Lobby").await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "editGeneralForumTopic");
    assert_eq!((&call.body["chat_id"], &call.body["name"]), (&json!(CHANNEL), &json!("Lobby")));
}

/// The General topic has no icon: asking for one fails before any request.
#[tokio::test]
async fn an_icon_for_the_general_topic_is_refused() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_chats").await;

    let error = client.edit_forum_topic(CHANNEL, 1).icon_emoji_id(EMOJI).await.unwrap_err();
    assert_eq!(unsupported(&error), Some("an icon for the General topic"));
    assert!(stub.calls_within(Duration::from_millis(200)).await.is_empty());
}

/// An edit that changes nothing sends nothing: the Bot API refuses an edit with no name and no icon.
#[tokio::test]
async fn an_edit_with_nothing_to_change_sends_nothing() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_chats").await;

    client.edit_forum_topic(CHANNEL, 5).await.unwrap();
    assert!(stub.calls_within(Duration::from_millis(200)).await.is_empty());
}

/// An ordinary forum topic is unpinned by its thread id; only a forum's General topic has a method without one.
#[tokio::test]
async fn a_topic_is_unpinned_by_its_thread_id() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_chats").await;

    client.unpin_all_forum_topic_messages(CHANNEL, 5).await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "unpinAllForumTopicMessages");
    assert_eq!((&call.body["chat_id"], &call.body["message_thread_id"]), (&json!(CHANNEL), &json!(5)));
}

/// A basic group has no per-member restrictions, so the call fails before anything is sent.
#[tokio::test]
async fn a_basic_group_cannot_restrict_a_member() {
    let mut stub = Stub::start(Vec::new()).await;
    let client = stub.client("bot_api_spec_chats").await;

    let error = client.restrict_chat_member(GROUP, USER, ChatPermissions::default()).await.unwrap_err();
    assert!(matches!(error, Error::InvalidArgument(_)), "{error:?}");
    assert!(stub.calls_within(Duration::from_millis(200)).await.is_empty());
}
