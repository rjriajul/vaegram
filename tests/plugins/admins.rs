//! The admins plugin: what it asks Telegram, what it remembers and whom it lets through.
#![cfg(feature = "plugins")]
// Telegram's answers to `channels.getParticipant` and member updates are built from TL types.
#![cfg(feature = "unstable-raw")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use vaegram::handlers::{Dep, Router};
use vaegram::plugins::{Admins, AdminsHandle};
use vaegram::prelude::*;
use vaegram::raw::{Identifiable, Serializable, base, types};
use vaegram::test::{Reply, Script, TestChat, TestMessage, TestUpdate, TestUser};
use vaegram::{Error, RpcError};

const GET: &str = "channels.getParticipant";
const USER: i64 = 7;
/// The id of the test client's bot.
const BOT: i64 = 1000;

fn chat(id: i64) -> i64 {
    TestChat::supergroup(id).id()
}

/// An admin who may delete messages and nothing else.
fn admin(user_id: i64) -> base::ChannelParticipant {
    let rights = types::ChatAdminRights { delete_messages: true, ..Default::default() };
    base::ChannelParticipant::ChannelParticipantAdmin(Box::new(types::ChannelParticipantAdmin {
        can_edit: false,
        is_self: false,
        user_id,
        inviter_id: None,
        promoted_by: 1,
        date: 1,
        admin_rights: base::ChatAdminRights::ChatAdminRights(Box::new(rights)),
        rank: None,
    }))
}

/// A client with the plugin, where Telegram calls everyone asked about an admin.
fn bot(plugin: Admins) -> (Client, Script, AdminsHandle) {
    let (client, script) = Client::scripted();
    script.auto_reply(true).on_call(GET, |_| {
        let found = types::channels::ChannelParticipant { participant: admin(USER), chats: vec![], users: vec![] };
        Reply::Raw(base::channels::ChannelParticipant::ChannelParticipant(Box::new(found)).to_bytes())
    });
    let admins = plugin.handle();
    client.plugin(plugin).unwrap();
    (client, script, admins)
}

fn requests(script: &Script) -> usize {
    script.calls().iter().filter(|call| call.method == GET).count()
}

/// The update that `user_id` was made an admin of the supergroup `channel_id`.
fn promoted(channel_id: i64, user_id: i64) -> TestUpdate {
    let update = types::UpdateChannelParticipant {
        via_chatlist: false,
        channel_id,
        date: 1,
        actor_id: 1,
        user_id,
        prev_participant: None,
        new_participant: Some(admin(user_id)),
        invite: None,
        qts: 0,
    };
    let updates = types::Updates {
        updates: vec![base::Update::UpdateChannelParticipant(Box::new(update))],
        users: vec![],
        chats: vec![],
        date: 1,
        seq: 0,
    };
    TestUpdate::Raw(base::Updates::Updates(Box::new(updates)))
}

#[tokio::test(start_paused = true)]
async fn an_answer_is_asked_once_and_again_after_it_expires() {
    let (_client, script, admins) = bot(Admins::new().cache_for(Duration::from_secs(60)));
    let (first, second) = tokio::join!(admins.is_admin(chat(9), USER), admins.is_admin(chat(9), USER));
    assert!(first.unwrap() && second.unwrap());
    assert!(!admins.is_owner(chat(9), USER).await.unwrap());
    assert!(admins.can(chat(9), USER, |p| p.can_delete_messages).await.unwrap());
    assert!(!admins.can(chat(9), USER, |p| p.can_restrict_members).await.unwrap());
    assert_eq!(requests(&script), 1);

    // Another chat, and another user, are other answers.
    admins.is_admin(chat(10), USER).await.unwrap();
    admins.is_admin(chat(9), 8).await.unwrap();
    assert_eq!(requests(&script), 3);

    tokio::time::advance(Duration::from_secs(61)).await;
    admins.is_admin(chat(9), USER).await.unwrap();
    assert_eq!(requests(&script), 4);
}

#[tokio::test]
async fn a_member_update_drops_only_that_members_answer() {
    let (_client, script, admins) = bot(Admins::new());
    for user in [USER, 8, BOT] {
        admins.is_admin(chat(9), user).await.unwrap();
    }
    admins.is_admin(chat(10), USER).await.unwrap();
    assert_eq!(requests(&script), 4);

    // About another user, and about the bot itself, which arrives as `MyChatMember`.
    for changed in [USER, BOT] {
        script.recorder().feed(promoted(9, changed)).await;
        admins.is_admin(chat(9), changed).await.unwrap();
    }
    assert_eq!(requests(&script), 6);

    admins.is_admin(chat(9), 8).await.unwrap();
    admins.is_admin(chat(10), USER).await.unwrap();
    assert_eq!(requests(&script), 6);
}

#[tokio::test]
async fn a_failed_request_is_an_error_and_is_not_remembered() {
    let (_client, script, admins) = bot(Admins::new());
    script.fail_next(GET, RpcError::new(400, "CHAT_ADMIN_REQUIRED", None));
    let failed = admins.is_admin(chat(9), USER).await;
    assert!(matches!(&failed, Err(Error::Rpc(e)) if e.name == "CHAT_ADMIN_REQUIRED"), "{failed:?}");
    assert!(admins.is_admin(chat(9), USER).await.unwrap());
    assert_eq!(requests(&script), 2);
}

#[tokio::test]
async fn guard_lets_admins_and_the_chat_itself_through() {
    let (client, script, _) = bot(Admins::new());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let mut router = Router::new();
    router.message().handle(filters::all(), move |msg: Message, Dep(admins): Dep<AdminsHandle>| {
        let log = log.clone();
        async move {
            let allowed = admins.guard(&msg).await?;
            log.lock().unwrap().push(allowed);
            Ok(())
        }
    });
    client.include_router(router);

    let group = || TestChat::supergroup(9);
    // A user; the group itself, as an anonymous admin writes; some other channel.
    for sender in [USER, chat(9), chat(11)] {
        script.recorder().feed(TestMessage::in_chat(group(), TestUser::new(sender), "/ban")).await;
    }
    assert_eq!(*seen.lock().unwrap(), [true, true, false]);
    assert_eq!(requests(&script), 1);
}

#[tokio::test]
async fn a_private_chat_needs_no_request() {
    let (_client, script, admins) = bot(Admins::new());
    assert!(admins.is_admin(USER, USER).await.unwrap());
    assert!(admins.can(USER, USER, |p| p.can_restrict_members).await.unwrap());
    assert!(!admins.is_admin(USER, 8).await.unwrap());
    assert!(script.calls().is_empty());
}

#[tokio::test]
async fn a_basic_groups_admin_can_moderate_but_not_add_admins() {
    let (_client, script, admins) = bot(Admins::new());
    script.on_call("messages.getFullChat", |_| {
        let mut full = Vec::new();
        types::messages::ChatFull::CONSTRUCTOR_ID.serialize(&mut full);
        types::ChatFull::CONSTRUCTOR_ID.serialize(&mut full);
        0u32.serialize(&mut full);
        5i64.serialize(&mut full);
        String::new().serialize(&mut full);
        let admin = types::ChatParticipantAdmin { user_id: USER, inviter_id: 1, date: 1, rank: None };
        let admin = base::ChatParticipant::ChatParticipantAdmin(Box::new(admin));
        let participants = types::ChatParticipants { chat_id: 5, participants: vec![admin], version: 1 };
        base::ChatParticipants::ChatParticipants(Box::new(participants)).serialize(&mut full);
        types::PeerNotifySettings::CONSTRUCTOR_ID.serialize(&mut full);
        0u32.serialize(&mut full);
        // No chats and no users.
        Vec::<i64>::new().serialize(&mut full);
        Vec::<i64>::new().serialize(&mut full);
        Reply::Raw(full)
    });
    assert!(admins.can(-5, USER, |p| p.can_restrict_members).await.unwrap());
    assert!(!admins.can(-5, USER, |p| p.can_promote_members).await.unwrap());
}
