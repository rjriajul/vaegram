//! Users, chats and members read from raw TL, the keyboard builders, and the chat id converters.
//!
//! The raw updates go through the real dispatcher, so every value here is what a handler would receive.

#![cfg(feature = "unstable-raw")]

use std::sync::{Arc, Mutex};

use vaegram::Client;
use vaegram::enums::{ChatMemberStatus, ChatType, PollType};
use vaegram::filters;
use vaegram::raw::{base, types};
use vaegram::test::{CallRecorder, TestUpdate};
use vaegram::types::{
    ButtonStyle, ChatMemberUpdated, ChatPermissions, ChatPrivileges, ForceReply, InlineAction, InlineKeyboardButton,
    InlineKeyboardMarkup, KeyboardButton, KeyboardButtonPollType, KeyboardButtonRequestChat,
    KeyboardButtonRequestUsers, LoginUrl, ReplyKeyboardMarkup, ReplyKeyboardRemove, ReplyMarkup,
    SwitchInlineQueryChosenChat, WebAppInfo,
};
use vaegram::utils::{get_channel_id, get_peer, get_peer_id};

/// A fixed date, so the dates read back are the ones put in.
const DATE: i32 = 1_700_000_000;
/// Who makes the change in a member update: a user that is not the test bot (id 1000).
const ACTOR: i64 = 1;
/// The member the updates are about.
const MEMBER: i64 = 77;

type Log = Arc<Mutex<Vec<ChatMemberUpdated>>>;

fn watch(client: &Client) -> Log {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let sink = log.clone();
    client.on_chat_member_updated(filters::all(), move |update| {
        let sink = sink.clone();
        async move {
            sink.lock().unwrap().push(update);
            Ok(())
        }
    });
    log
}

fn watch_my(client: &Client) -> Log {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let sink = log.clone();
    client.on_my_chat_member(filters::all(), move |update| {
        let sink = sink.clone();
        async move {
            sink.lock().unwrap().push(update);
            Ok(())
        }
    });
    log
}

/// Takes the oldest update no test read yet.
fn next_update(log: &Log) -> ChatMemberUpdated {
    let mut updates = log.lock().unwrap();
    assert!(!updates.is_empty(), "no chat member update reached a handler");
    updates.remove(0)
}

async fn feed(recorder: &CallRecorder, updates: types::Updates) {
    recorder.feed(TestUpdate::Raw(base::Updates::Updates(Box::new(updates)))).await;
}

fn username(name: &str, active: bool) -> base::Username {
    let username = types::Username { active, ..types::Username::new(name.to_owned()) };
    base::Username::Username(Box::new(username))
}

/// The banned rights with `until_date`; every other right is left granted.
fn banned_rights(until_date: i32, view_messages: bool, send_photos: bool) -> base::ChatBannedRights {
    let rights = types::ChatBannedRights { view_messages, send_photos, ..types::ChatBannedRights::new(until_date) };
    base::ChatBannedRights::ChatBannedRights(Box::new(rights))
}

fn member_peer() -> base::Peer {
    base::Peer::PeerUser(types::PeerUser { user_id: MEMBER })
}

fn banned(peer: base::Peer, left: bool, rights: base::ChatBannedRights) -> base::ChannelParticipant {
    let participant =
        types::ChannelParticipantBanned { left, ..types::ChannelParticipantBanned::new(peer, ACTOR, DATE, rights) };
    base::ChannelParticipant::ChannelParticipantBanned(Box::new(participant))
}

fn plain_member(until: Option<i32>) -> base::ChannelParticipant {
    let participant =
        types::ChannelParticipant { subscription_until_date: until, ..types::ChannelParticipant::new(MEMBER, DATE) };
    base::ChannelParticipant::ChannelParticipant(Box::new(participant))
}

fn channel_entity(id: i64, megagroup: bool, forum: bool, title: &str) -> base::Chat {
    let channel = types::Channel {
        megagroup,
        broadcast: !megagroup,
        forum,
        ..types::Channel::new(id, title.to_owned(), base::ChatPhoto::ChatPhotoEmpty, 0)
    };
    base::Chat::Channel(Box::new(channel))
}

fn channel_update(
    participant: base::ChannelParticipant,
    users: Vec<base::User>,
    chats: Vec<base::Chat>,
) -> types::Updates {
    let update = types::UpdateChannelParticipant {
        new_participant: Some(participant),
        ..types::UpdateChannelParticipant::new(5, DATE, ACTOR, MEMBER, 0)
    };
    types::Updates {
        updates: vec![base::Update::UpdateChannelParticipant(Box::new(update))],
        users,
        chats,
        date: DATE,
        seq: 0,
    }
}

fn chat_update(participant: base::ChatParticipant, chats: Vec<base::Chat>) -> types::Updates {
    let update = types::UpdateChatParticipant {
        new_participant: Some(participant),
        ..types::UpdateChatParticipant::new(3, DATE, ACTOR, MEMBER, 0)
    };
    types::Updates {
        updates: vec![base::Update::UpdateChatParticipant(Box::new(update))],
        users: Vec::new(),
        chats,
        date: DATE,
        seq: 0,
    }
}

// Chat ids: the Bot-API view of a TL peer, at the edges.

#[test]
fn bot_api_ids_read_back_for_every_peer_kind() {
    let ids = [
        i64::MIN,
        -1_000_000_000_001,
        -1_000_000_000_000,
        -999_999_999_999,
        -1,
        0,
        1,
        42,
        9_000_000_000,
        i64::MAX,
        get_channel_id(1234),
    ];
    for id in ids {
        assert_eq!(get_peer_id(&get_peer(id)), id, "{id}");
    }
    assert_eq!(get_peer(42), base::Peer::PeerUser(types::PeerUser { user_id: 42 }));
    assert_eq!(get_peer(0), base::Peer::PeerChat(types::PeerChat { chat_id: 0 }));
    assert_eq!(get_peer(-5), base::Peer::PeerChat(types::PeerChat { chat_id: 5 }));
    assert_eq!(get_peer(get_channel_id(5)), base::Peer::PeerChannel(types::PeerChannel { channel_id: 5 }));
}

#[test]
fn a_basic_group_and_a_channel_with_the_same_number_are_two_peers() {
    let group = get_peer(-5);
    let channel = get_peer(get_channel_id(5));
    assert!(matches!(group, base::Peer::PeerChat(_)));
    assert!(matches!(channel, base::Peer::PeerChannel(_)));
    assert_eq!((get_peer_id(&group), get_peer_id(&channel)), (-5, -1_000_000_000_005));
    assert_ne!(get_peer_id(&group), get_peer_id(&channel));
}

#[test]
fn the_channel_band_starts_at_the_offset() {
    // -1000000000000 is the first channel id; one more is a basic group again.
    assert!(matches!(get_peer(-1_000_000_000_000), base::Peer::PeerChannel(_)));
    assert!(matches!(get_peer(-999_999_999_999), base::Peer::PeerChat(_)));
    assert_eq!(get_channel_id(0), -1_000_000_000_000);
    assert_eq!(get_peer_id(&get_peer(-1_000_000_000_000)), -1_000_000_000_000);
}

#[test]
fn ids_at_the_i64_limits_do_not_panic() {
    for id in [i64::MIN, i64::MIN + 1, i64::MAX - 1, i64::MAX] {
        assert_eq!(get_peer_id(&get_peer(id)), id, "{id}");
    }
    // A channel id past i64::MAX wraps, as the doc says, instead of panicking.
    assert!(get_channel_id(i64::MAX) > 0);
}

// Users, read from the users an update carries.

#[tokio::test]
async fn a_user_without_a_name_reads_as_an_empty_name() {
    let (client, recorder) = Client::recording();
    let log = watch(&client);
    let nameless = base::User::User(Box::new(types::User {
        deleted: true,
        bot: true,
        last_name: Some("Bot".into()),
        ..types::User::new(MEMBER)
    }));
    let chat = || channel_entity(5, true, false, "Chat");
    feed(&recorder, channel_update(plain_member(None), vec![nameless], vec![chat()])).await;

    let member = next_update(&log).new_chat_member.expect("a member");
    let user = member.user;
    assert_eq!((user.id, user.first_name.as_str()), (MEMBER, ""), "no name is an empty first name");
    assert_eq!(user.last_name.as_deref(), Some("Bot"));
    assert!(user.is_deleted && user.is_bot);
    assert_eq!((user.username.as_deref(), user.usernames.len()), (None, 0));

    // No user object at all for the id: the same empty name, and nothing else.
    feed(&recorder, channel_update(plain_member(None), Vec::new(), vec![chat()])).await;
    let user = next_update(&log).new_chat_member.expect("a member").user;
    assert_eq!((user.id, user.first_name.as_str()), (MEMBER, ""));
    assert_eq!((user.username, user.photo.is_some(), user.is_bot), (None, false, false));
}

#[tokio::test]
async fn the_first_active_username_supplies_a_missing_main_one() {
    let (client, recorder) = Client::recording();
    let log = watch(&client);
    let status = types::EmojiStatus { until: Some(DATE + 10), ..types::EmojiStatus::new(5) };
    let user = base::User::User(Box::new(types::User {
        usernames: Some(vec![username("old", false), username("live", true)]),
        emoji_status: Some(base::EmojiStatus::EmojiStatus(Box::new(status))),
        ..types::User::new(MEMBER)
    }));
    let chat = || channel_entity(5, true, false, "Chat");
    feed(&recorder, channel_update(plain_member(None), vec![user], vec![chat()])).await;

    let user = next_update(&log).new_chat_member.expect("a member").user;
    assert_eq!(user.username.as_deref(), Some("live"), "the first active one");
    assert_eq!(user.usernames.len(), 2);
    assert_eq!((user.usernames[0].username.as_str(), user.usernames[0].is_active), ("old", false));
    let status = user.emoji_status.expect("an emoji status");
    assert_eq!((status.custom_emoji_id, status.until), (5, Some(DATE + 10)));

    // A main username, when Telegram sends one, wins over the list.
    let user = base::User::User(Box::new(types::User {
        username: Some("main".into()),
        usernames: Some(vec![username("live", true)]),
        ..types::User::new(MEMBER)
    }));
    feed(&recorder, channel_update(plain_member(None), vec![user], vec![chat()])).await;
    assert_eq!(next_update(&log).new_chat_member.expect("a member").user.username.as_deref(), Some("main"));
}

// Chats, read from the chats an update carries.

#[tokio::test]
async fn a_supergroup_chat_reads_its_title_username_and_topics() {
    let (client, recorder) = Client::recording();
    let log = watch(&client);
    let channel = types::Channel {
        megagroup: true,
        forum: true,
        username: Some("main".into()),
        usernames: Some(vec![username("old", false), username("live", true)]),
        participants_count: Some(11),
        ..types::Channel::new(5, "Supper".into(), base::ChatPhoto::ChatPhotoEmpty, 0)
    };
    feed(&recorder, channel_update(plain_member(None), Vec::new(), vec![base::Chat::Channel(Box::new(channel))])).await;

    let updated = next_update(&log);
    assert_eq!((updated.chat.id, updated.chat.kind), (get_channel_id(5), ChatType::Supergroup));
    assert_eq!(updated.chat.title.as_deref(), Some("Supper"));
    // `channel.username` is the main active username (api.tl `channel`); the list only adds the others.
    assert_eq!(updated.chat.username.as_deref(), Some("main"), "the main username");
    assert_eq!(updated.chat.usernames.len(), 2);
    assert_eq!(updated.chat.members_count, Some(11));
    assert!(updated.chat.is_forum, "the forum flag");
    assert!(!updated.chat.is_admin && !updated.chat.is_banned);
    assert_eq!(updated.chat.permissions, None, "no default rights in the update");
    assert_eq!((updated.from_user.id, updated.from_user.first_name.as_str()), (ACTOR, ""));
}

#[tokio::test]
async fn a_channel_is_a_channel_and_a_forbidden_one_keeps_its_ban() {
    let (client, recorder) = Client::recording();
    let log = watch(&client);

    let chat = channel_entity(5, false, false, "News");
    feed(&recorder, channel_update(plain_member(None), Vec::new(), vec![chat])).await;
    let chat = next_update(&log).chat;
    assert_eq!((chat.kind, chat.is_banned), (ChatType::Channel, false));

    // Kicked out: Telegram sends the channel forbidden, with the date the ban ends.
    let forbidden = base::Chat::ChannelForbidden(Box::new(types::ChannelForbidden {
        broadcast: true,
        until_date: Some(50),
        ..types::ChannelForbidden::new(5, 1, "News".into())
    }));
    feed(&recorder, channel_update(plain_member(None), Vec::new(), vec![forbidden])).await;
    let chat = next_update(&log).chat;
    assert_eq!(chat.kind, ChatType::Channel);
    assert!(chat.is_banned);
    assert_eq!(chat.banned_until_date, Some(50));

    // A forbidden supergroup, banned with no end date.
    let forbidden = base::Chat::ChannelForbidden(Box::new(types::ChannelForbidden {
        megagroup: true,
        ..types::ChannelForbidden::new(5, 1, "Old".into())
    }));
    feed(&recorder, channel_update(plain_member(None), Vec::new(), vec![forbidden])).await;
    let chat = next_update(&log).chat;
    assert_eq!(chat.kind, ChatType::Supergroup);
    assert_eq!((chat.is_banned, chat.banned_until_date), (true, None));
    assert!(log.lock().unwrap().is_empty(), "no extra updates");
}

#[tokio::test]
async fn a_forbidden_basic_group_is_banned_and_has_no_member_count() {
    let (client, recorder) = Client::recording();
    let log = watch(&client);
    let chat = base::Chat::ChatForbidden(Box::new(types::ChatForbidden { id: 3, title: "Old".into() }));
    let owner = types::ChatParticipantCreator::new(MEMBER);
    feed(&recorder, chat_update(base::ChatParticipant::ChatParticipantCreator(Box::new(owner)), vec![chat])).await;

    let updated = next_update(&log);
    assert_eq!((updated.chat.id, updated.chat.kind), (-3, ChatType::Group));
    assert!(updated.chat.is_banned);
    assert_eq!(updated.chat.title.as_deref(), Some("Old"));
    assert_eq!(updated.chat.members_count, None, "no count for a chat you cannot read");
}

#[tokio::test]
async fn a_basic_group_reads_admin_rights_and_the_default_permissions() {
    let (client, recorder) = Client::recording();
    let log = watch(&client);
    let managed = types::ChatBannedRights { send_photos: true, ..types::ChatBannedRights::new(0) };
    let rights = types::ChatAdminRights { ban_users: true, ..types::ChatAdminRights::new() };
    let chat = base::Chat::Chat(Box::new(types::Chat {
        creator: true,
        noforwards: true,
        admin_rights: Some(base::ChatAdminRights::ChatAdminRights(Box::new(rights))),
        default_banned_rights: Some(base::ChatBannedRights::ChatBannedRights(Box::new(managed))),
        ..types::Chat::new(3, "Group".into(), base::ChatPhoto::ChatPhotoEmpty, 7, DATE, 1)
    }));
    let owner = types::ChatParticipantCreator::new(MEMBER);
    feed(&recorder, chat_update(base::ChatParticipant::ChatParticipantCreator(Box::new(owner)), vec![chat.clone()]))
        .await;

    let updated = next_update(&log);
    assert_eq!((updated.chat.id, updated.chat.kind), (-3, ChatType::Group));
    assert_eq!((updated.chat.is_admin, updated.chat.is_creator), (true, true));
    assert_eq!(updated.chat.members_count, Some(7));
    assert!(updated.chat.has_protected_content, "noforwards");
    assert_eq!(updated.chat.privileges, Some(ChatPrivileges::new().can_restrict_members(true)));
    assert_eq!(
        updated.chat.permissions,
        Some(ChatPermissions::ALL.can_send_photos(false)),
        "only the banned right is off"
    );
    let owner = updated.new_chat_member.expect("an owner");
    assert_eq!(owner.status, ChatMemberStatus::Owner);
    assert_eq!((owner.privileges, owner.joined_date, owner.is_member), (None, None, true));

    // A basic group admin: no rights to carry, invited by the actor.
    let admin = types::ChatParticipantAdmin::new(MEMBER, ACTOR, DATE);
    feed(&recorder, chat_update(base::ChatParticipant::ChatParticipantAdmin(Box::new(admin)), vec![chat])).await;
    let admin = next_update(&log).new_chat_member.expect("an admin");
    assert_eq!(admin.status, ChatMemberStatus::Administrator);
    assert_eq!(admin.invited_by.map(|u| u.id), Some(ACTOR));
    assert_eq!((admin.privileges, admin.can_be_edited), (None, false));
}

// ChatMember: the status a Telegram participant maps to.

#[tokio::test]
async fn a_restricted_member_keeps_every_right_but_the_banned_one() {
    let (client, recorder) = Client::recording();
    let log = watch(&client);
    let chat = channel_entity(5, true, false, "Chat");
    feed(
        &recorder,
        channel_update(banned(member_peer(), false, banned_rights(0, false, true)), Vec::new(), vec![chat]),
    )
    .await;

    let member = next_update(&log).new_chat_member.expect("a member");
    assert_eq!(member.status, ChatMemberStatus::Restricted);
    assert_eq!((member.is_member, member.until_date), (true, None), "until_date 0 is forever");
    assert_eq!(member.permissions, Some(ChatPermissions::ALL.can_send_photos(false)));
    assert_eq!(member.restricted_by.map(|u| u.id), Some(ACTOR));
    assert_eq!(member.joined_date, Some(DATE));
    assert_eq!((member.chat, member.promoted_by), (None, None));
}

#[tokio::test]
async fn a_restricted_member_who_left_has_no_join_date() {
    let (client, recorder) = Client::recording();
    let log = watch(&client);
    let chat = channel_entity(5, true, false, "Chat");
    feed(&recorder, channel_update(banned(member_peer(), true, banned_rights(0, false, true)), Vec::new(), vec![chat]))
        .await;

    let member = next_update(&log).new_chat_member.expect("a member");
    assert_eq!(member.status, ChatMemberStatus::Restricted, "still restricted, only outside");
    assert!(!member.is_member);
    // `ChatMember::joined_date` is documented as `None` "for owners and members who left".
    assert_eq!(member.joined_date, None, "a member who left has no join date");
}

#[tokio::test]
async fn a_banned_member_has_no_permissions_and_zero_until_date_is_forever() {
    let (client, recorder) = Client::recording();
    let log = watch(&client);
    let chat = || channel_entity(5, true, false, "Chat");
    feed(
        &recorder,
        channel_update(banned(member_peer(), false, banned_rights(0, true, false)), Vec::new(), vec![chat()]),
    )
    .await;

    let member = next_update(&log).new_chat_member.expect("a member");
    assert_eq!(member.status, ChatMemberStatus::Banned);
    assert_eq!((member.is_member, member.permissions.is_none(), member.until_date), (false, true, None));

    feed(
        &recorder,
        channel_update(banned(member_peer(), false, banned_rights(5_000, true, false)), Vec::new(), vec![chat()]),
    )
    .await;
    let member = next_update(&log).new_chat_member.expect("a member");
    assert_eq!((member.status, member.until_date), (ChatMemberStatus::Banned, Some(5_000)));
}

#[tokio::test]
async fn a_members_until_date_is_its_paid_subscription() {
    let (client, recorder) = Client::recording();
    let log = watch(&client);
    let participant =
        types::ChannelParticipant { rank: Some("vip".into()), ..types::ChannelParticipant::new(MEMBER, DATE) };
    let chat = channel_entity(5, true, false, "Chat");
    feed(
        &recorder,
        channel_update(
            base::ChannelParticipant::ChannelParticipant(Box::new(types::ChannelParticipant {
                subscription_until_date: Some(99),
                ..participant
            })),
            Vec::new(),
            vec![chat],
        ),
    )
    .await;

    let member = next_update(&log).new_chat_member.expect("a member");
    assert_eq!(member.status, ChatMemberStatus::Member);
    assert_eq!((member.joined_date, member.until_date), (Some(DATE), Some(99)));
    assert_eq!(member.custom_title.as_deref(), Some("vip"));
    assert!(member.is_member && member.privileges.is_none() && member.permissions.is_none());
}

#[tokio::test]
async fn a_banned_channel_names_the_chat_and_only_its_id_as_the_user() {
    let (client, recorder) = Client::recording();
    let log = watch(&client);
    let peer = get_peer(get_channel_id(9));
    let chat = channel_entity(9, true, false, "Hidden");
    feed(&recorder, channel_update(banned(peer, false, banned_rights(0, true, false)), Vec::new(), vec![chat])).await;

    let member = next_update(&log).new_chat_member.expect("a member");
    assert_eq!(member.user.id, get_channel_id(9));
    assert_eq!(member.user.first_name, "", "a chat has no name in `user`");
    assert_eq!(member.status, ChatMemberStatus::Banned);
    let chat = member.chat.expect("the chat, not a user");
    assert_eq!((chat.id, chat.kind), (get_channel_id(9), ChatType::Supergroup));
    assert_eq!(chat.title.as_deref(), Some("Hidden"));
}

#[tokio::test]
async fn a_left_participant_is_left_without_rights_dates_or_chat() {
    let (client, recorder) = Client::recording();
    let log = watch(&client);
    let left = base::ChannelParticipant::ChannelParticipantLeft(Box::new(types::ChannelParticipantLeft {
        peer: member_peer(),
    }));
    let chat = channel_entity(5, true, false, "Chat");
    feed(&recorder, channel_update(left, Vec::new(), vec![chat])).await;

    let member = next_update(&log).new_chat_member.expect("a member");
    assert_eq!(member.status, ChatMemberStatus::Left);
    assert_eq!((member.is_member, member.joined_date, member.chat), (false, None, None));
    assert_eq!(member.user.id, MEMBER);
    assert!(member.privileges.is_none() && !member.can_be_edited);
}

#[tokio::test]
async fn a_channel_owner_carries_its_rights_and_rank() {
    let (client, recorder) = Client::recording();
    let log = watch(&client);
    let rights = types::ChatAdminRights { pin_messages: true, ..types::ChatAdminRights::new() };
    let creator = types::ChannelParticipantCreator {
        rank: Some("boss".into()),
        ..types::ChannelParticipantCreator::new(MEMBER, base::ChatAdminRights::ChatAdminRights(Box::new(rights)))
    };
    let chat = channel_entity(5, true, false, "Chat");
    feed(
        &recorder,
        channel_update(base::ChannelParticipant::ChannelParticipantCreator(Box::new(creator)), Vec::new(), vec![chat]),
    )
    .await;

    let member = next_update(&log).new_chat_member.expect("an owner");
    assert_eq!(member.status, ChatMemberStatus::Owner);
    assert_eq!(member.privileges, Some(ChatPrivileges::new().can_pin_messages(true)));
    assert_eq!((member.custom_title.as_deref(), member.joined_date), (Some("boss"), None));
    assert_eq!((member.promoted_by, member.restricted_by, member.invited_by), (None, None, None));
}

#[tokio::test]
async fn stopping_the_bot_reads_as_a_ban_in_the_private_chat() {
    let (client, recorder) = Client::recording();
    let log = watch_my(&client);
    let ann = base::User::User(Box::new(types::User { first_name: Some("Ann".into()), ..types::User::new(7) }));
    let update = types::UpdateBotStopped { user_id: 7, date: DATE, stopped: true, qts: 0 };
    let updates = types::Updates {
        updates: vec![base::Update::UpdateBotStopped(Box::new(update))],
        users: vec![ann],
        chats: Vec::new(),
        date: DATE,
        seq: 0,
    };
    feed(&recorder, updates).await;

    let updated = next_update(&log);
    assert_eq!((updated.chat.id, updated.chat.kind), (7, ChatType::Private));
    assert_eq!(updated.chat.first_name.as_deref(), Some("Ann"));
    assert_eq!(updated.chat.title, None);
    assert_eq!(updated.from_user.first_name.as_str(), "Ann");
    let old = updated.old_chat_member.expect("the old member");
    let new = updated.new_chat_member.expect("the new member");
    assert_eq!((old.status, new.status), (ChatMemberStatus::Member, ChatMemberStatus::Banned));
    assert_eq!((old.is_member, new.is_member), (true, false));
    assert!(new.user.is_bot, "the bot is the member");
}

// The keyboard builders.

#[test]
fn inline_rows_fill_in_order_and_a_button_less_row_adds_nothing() {
    let empty = InlineKeyboardMarkup::default();
    assert!(empty.rows.is_empty());

    let keyboard =
        InlineKeyboardMarkup::default().callback("a", "1").url("b", "https://t.me").row().row().callback("c", "3");
    assert_eq!(keyboard.rows.len(), 2);
    assert_eq!((keyboard.rows[0].len(), keyboard.rows[1].len()), (2, 1));
    assert_eq!(keyboard.rows[0][0].text, "a");
    assert_eq!(keyboard.rows[0][1].action, InlineAction::Url("https://t.me".into()));

    // No button, no row: `.buttons([])` after `.row()` leaves the keyboard empty.
    assert!(InlineKeyboardMarkup::default().row().buttons([]).rows.is_empty());
    // `.button` after `new` joins the last row passed in.
    let keyboard = InlineKeyboardMarkup::new([vec![InlineKeyboardButton::disabled("x")]]).callback("y", "y");
    assert_eq!((keyboard.rows.len(), keyboard.rows[0][1].text.as_str()), (1, "y"));
}

#[test]
fn an_empty_last_row_takes_the_next_button_and_still_counts() {
    let keyboard = InlineKeyboardMarkup::new([Vec::new(), vec![InlineKeyboardButton::disabled("a")]]).row();
    assert_eq!(keyboard.rows.len(), 3, "the new row counts before a button lands in it");
    let keyboard = keyboard.callback("b", "b");
    assert_eq!(keyboard.rows.len(), 3, "the button goes into the empty row");
    assert_eq!(keyboard.rows[2].len(), 1);
    assert!(keyboard.rows[0].is_empty(), "the row passed in empty stays empty");
}

#[test]
fn every_inline_button_kind_keeps_its_action() {
    let chosen = SwitchInlineQueryChosenChat::new("q").allow_user_chats(true);
    let login = LoginUrl::new("https://example.com").forward_text("in").request_write_access(true);
    let app = WebAppInfo::new("https://a.b/app");
    let cases = [
        (InlineKeyboardButton::callback("t", "d"), InlineAction::Callback("d".into())),
        (InlineKeyboardButton::url("t", "u"), InlineAction::Url("u".into())),
        (InlineKeyboardButton::switch_inline_query("t", "q"), InlineAction::SwitchInlineQuery("q".into())),
        (
            InlineKeyboardButton::switch_inline_query_current_chat("t", "q"),
            InlineAction::SwitchInlineQueryCurrentChat("q".into()),
        ),
        (InlineKeyboardButton::copy_text("t", "c"), InlineAction::CopyText("c".into())),
        (InlineKeyboardButton::disabled("t"), InlineAction::Disabled),
        (InlineKeyboardButton::callback_game("t"), InlineAction::CallbackGame),
        (InlineKeyboardButton::pay("t"), InlineAction::Pay),
        (InlineKeyboardButton::callback_with_password("t", "p"), InlineAction::CallbackWithPassword("p".into())),
        (InlineKeyboardButton::web_app("t", app.clone()), InlineAction::WebApp(app)),
        (InlineKeyboardButton::login_url("t", login.clone()), InlineAction::LoginUrl(login)),
        (InlineKeyboardButton::user_profile("t", 7), InlineAction::UserProfile(7)),
        (
            InlineKeyboardButton::switch_inline_query_chosen_chat("t", chosen.clone()),
            InlineAction::SwitchInlineQueryChosenChat(chosen),
        ),
    ];
    for (button, action) in cases {
        assert_eq!(button.action, action, "{}", button.text);
        assert_eq!(button.style, ButtonStyle::Default);
        assert_eq!(button.icon_custom_emoji_id, None);
    }
}

#[test]
fn callback_data_is_kept_exactly_as_given() {
    // Telegram documents callback data as 1-64 bytes (the `callback_data` field of `InlineKeyboardButton`); a
    // value at that limit is kept as given, and `InlineKeyboardMarkup::validate` refuses longer data.
    let longest = "x".repeat(64);
    let keyboard = InlineKeyboardMarkup::default().callback("ok", &longest);
    assert_eq!(keyboard.rows[0][0].action, InlineAction::Callback(longest));
}

#[test]
fn reply_keyboard_starts_resized_and_keeps_its_flags() {
    let keyboard = ReplyKeyboardMarkup::default();
    let plain = (keyboard.resize, keyboard.one_time, keyboard.persistent, keyboard.selective, keyboard.force_reply);
    assert_eq!(plain, (true, false, false, false, false));
    assert_eq!(keyboard.placeholder, None);
    assert_eq!(keyboard, ReplyKeyboardMarkup::new([]), "default is new with no rows");

    let keyboard = ReplyKeyboardMarkup::default()
        .text("a")
        .row()
        .text("b")
        .one_time(true)
        .persistent(true)
        .selective(true)
        .force_reply(true)
        .placeholder("say")
        .resize(false);
    assert_eq!(keyboard.rows.len(), 2);
    let flags = (keyboard.resize, keyboard.one_time, keyboard.persistent, keyboard.selective, keyboard.force_reply);
    assert_eq!(flags, (false, true, true, true, true));
    assert_eq!(keyboard.placeholder.as_deref(), Some("say"));

    // A row break with no button after it adds nothing, as on an inline keyboard.
    assert_eq!(ReplyKeyboardMarkup::default().row().rows.len(), 0);
}

#[test]
fn reply_buttons_keep_each_request_and_each_style() {
    let users = KeyboardButtonRequestUsers::new(1).max_quantity(3).request_username(true).user_is_premium(false);
    let chat = KeyboardButtonRequestChat::new(2).chat_is_channel(true).request_title(true);
    let poll = KeyboardButtonPollType::new(PollType::Quiz);
    let app = WebAppInfo::new("https://a.b/app");
    let button = KeyboardButton::new("b")
        .request_contact(true)
        .request_location(true)
        .request_users(users.clone())
        .request_chat(chat.clone())
        .request_poll(poll)
        .web_app(app.clone())
        .icon_custom_emoji_id(9);
    assert!(button.request_contact && button.request_location);
    assert_eq!(button.request_users, Some(users));
    assert_eq!(button.request_chat, Some(chat));
    assert_eq!(button.request_poll, Some(poll));
    assert_eq!(button.web_app, Some(app));
    assert_eq!(button.icon_custom_emoji_id, Some(9));
    assert_eq!(button.request_managed_bot, None);

    let plain = KeyboardButton::new("p");
    assert!(!plain.request_contact && !plain.request_location);
    assert!(plain.request_users.is_none() && plain.web_app.is_none() && plain.request_poll.is_none());
    assert_eq!((plain.style, plain.icon_custom_emoji_id), (ButtonStyle::Default, None));
}

#[test]
fn remove_and_force_reply_become_their_markups() {
    let remove = ReplyKeyboardRemove::new().selective(true);
    assert_eq!(ReplyMarkup::from(remove), ReplyMarkup::Remove(remove));
    assert!(!ReplyKeyboardRemove::new().selective);
    assert_eq!(ReplyKeyboardRemove::new(), ReplyKeyboardRemove::default());

    let forced = ForceReply::new().selective(true).placeholder("why");
    assert_eq!(ReplyMarkup::from(forced.clone()), ReplyMarkup::ForceReply(forced.clone()));
    assert_eq!((forced.selective, forced.placeholder.as_deref()), (true, Some("why")));
    assert_eq!(ForceReply::new(), ForceReply::default());

    let inline = InlineKeyboardMarkup::default().callback("a", "1");
    assert_eq!(ReplyMarkup::from(inline.clone()), ReplyMarkup::Inline(inline));
    let keyboard = ReplyKeyboardMarkup::default().text("a");
    assert_eq!(ReplyMarkup::from(keyboard.clone()), ReplyMarkup::Keyboard(keyboard));
    assert_ne!(ReplyMarkup::from(ReplyKeyboardRemove::new()), ReplyMarkup::from(ForceReply::new()));
}
