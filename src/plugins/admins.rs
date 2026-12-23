//! Answers "is this user an admin here?" and remembers the answer, so a bot doesn't ask Telegram on every message.
//!
//! ```no_run
//! use vaegram::handlers::{Dep, Router};
//! use vaegram::plugins::{Admins, AdminsHandle};
//! use vaegram::prelude::*;
//!
//! # fn f(client: &Client) -> Result<()> {
//! client.plugin(Admins::new())?;
//!
//! let mut router = Router::new();
//! router.message().handle(filters::command("ban"), |msg: Message, Dep(admins): Dep<AdminsHandle>| async move {
//!     if admins.guard(&msg).await? {
//!         msg.reply("You may do that.").await?;
//!     }
//!     Ok(())
//! });
//! client.include_router(router);
//! # Ok(()) }
//! ```
//!
//! Limits:
//! - Answers are kept in memory for 5 minutes, at most 10,000 of them; a restart asks Telegram again.
//! - A change of a member's status drops their answer at once, but Telegram tells only a bot that is an admin of the
//!   chat. Anyone else sees the change once the answer is too old.
//! - The rights of an anonymous admin can't be known: a message sent as the group doesn't say who wrote it.
//! - A message a user sends as a channel of theirs counts as not from an admin, the linked channel included. Only the
//!   posts Telegram itself forwards from the linked channel count.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::Duration;

use tokio::sync::OnceCell;
use tokio::time::Instant;

use super::{Plugin, Setup};
use crate::Client;
use crate::client::Inner;
use crate::enums::ChatMemberStatus;
use crate::errors::{Error, Result};
use crate::handlers::{Next, UpdateContext, UpdateKind};
use crate::types::{ChatMember, ChatMemberUpdated, ChatPrivileges, Message};

const DEFAULT_TTL: Duration = Duration::from_secs(5 * 60);

/// The most answers kept. When it is reached, the old ones go, and then any until a quarter is free again.
const MAX_ANSWERS: usize = 10_000;

const NOT_INSTALLED: Error =
    Error::InvalidArgument("add the Admins plugin to a client, and keep the client, to ask it");

/// The plugin: add it with [`Client::plugin`], then take [`AdminsHandle`] in handlers as a
/// [`Dep`](crate::handlers::Dep). The [module docs](self) have an example and the limits.
#[must_use = "a plugin does nothing until `client.plugin(..)` adds it"]
pub struct Admins {
    ttl: Duration,
    handle: AdminsHandle,
}

impl Admins {
    /// Keeps each answer for 5 minutes.
    pub fn new() -> Self {
        Admins { ttl: DEFAULT_TTL, handle: AdminsHandle(Arc::default()) }
    }

    /// Sets how long an answer is kept. Zero asks Telegram every time.
    pub fn cache_for(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// The handle handlers get, for code outside them. It answers once the plugin is added to a client.
    pub fn handle(&self) -> AdminsHandle {
        self.handle.clone()
    }
}

impl Default for Admins {
    fn default() -> Self {
        Admins::new()
    }
}

impl fmt::Debug for Admins {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Admins").field("ttl", &self.ttl).finish_non_exhaustive()
    }
}

impl Plugin for Admins {
    fn name(&self) -> &str {
        "admins"
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        // Weak, since the client holds this handle: a strong clone would keep it alive for good.
        let bound = Bound { client: Arc::downgrade(&setup.client().0), ttl: self.ttl };
        // Only this call sets it: `install` takes the only `Admins` of this handle.
        let _ = self.handle.0.bound.set(bound);
        for kind in [UpdateKind::ChatMemberUpdated, UpdateKind::MyChatMember] {
            let handle = self.handle();
            setup.outer_middleware_for(kind, move |ctx: UpdateContext, next: Next| {
                if let Some(change) = ctx.event::<ChatMemberUpdated>() {
                    handle.forget(change);
                }
                next.run(ctx)
            });
        }
        setup.provide(self.handle);
        Ok(())
    }
}

/// Asks who is an admin where. Handlers take it as `Dep<AdminsHandle>`; clones share the answers.
///
/// Chat and user ids are Bot API ids. In a private chat the user is their own admin and owner, with every right. An
/// id asking about its own chat, as the sender of an anonymous admin's message does, is an admin with no known rights.
/// A request that fails is an `Err`: it is not remembered and never counts as a yes.
#[derive(Clone)]
pub struct AdminsHandle(Arc<Shared>);

impl AdminsHandle {
    /// Whether the user is an admin or the owner of the chat.
    pub async fn is_admin(&self, chat_id: i64, user_id: i64) -> Result<bool> {
        Ok(self.standing(chat_id, user_id).await?.rights.is_some())
    }

    /// Whether the user is the owner of the chat.
    pub async fn is_owner(&self, chat_id: i64, user_id: i64) -> Result<bool> {
        Ok(self.standing(chat_id, user_id).await?.owner)
    }

    /// Whether the user is an admin with this right, as in `can(chat, user, |p| p.can_delete_messages)`. The owner
    /// has every right. In a basic group, where Telegram names no rights, an admin has the ones such a group gives:
    /// all about members, messages, pins and video chats, but not adding admins.
    pub async fn can(
        &self,
        chat_id: i64,
        user_id: i64,
        right: impl FnOnce(&ChatPrivileges) -> bool + Send,
    ) -> Result<bool> {
        Ok(self.standing(chat_id, user_id).await?.rights.is_some_and(|rights| right(&rights)))
    }

    /// Whether the message comes from an admin: `false` means don't do what it asks.
    ///
    /// A message sent as the chat itself is from an anonymous admin, or in a channel a post only admins can make, so
    /// it passes. So does a post Telegram forwarded from the linked channel into its group. A message sent as any
    /// other chat doesn't.
    pub async fn guard(&self, message: &Message) -> Result<bool> {
        if message.is_automatic_forward {
            return Ok(true);
        }
        if let Some(sender) = &message.sender_chat {
            return Ok(sender.id == message.chat.id);
        }
        match &message.from_user {
            Some(user) => self.is_admin(message.chat.id, user.id).await,
            None => Ok(false),
        }
    }

    async fn standing(&self, chat_id: i64, user_id: i64) -> Result<Standing> {
        let bound = self.0.bound.get().ok_or(NOT_INSTALLED)?;
        if chat_id == user_id {
            return Ok(if chat_id > 0 {
                Standing::owner(false)
            } else {
                let rights = ChatPrivileges::default().is_anonymous(true);
                Standing { owner: false, rights: Some(rights) }
            });
        }
        // Nobody else has a say in a private chat.
        if chat_id > 0 {
            return Ok(Standing { owner: false, rights: None });
        }
        // Whoever else asks meanwhile waits on the same cell, so there is one request. A failure leaves it empty.
        let answer = self.answer((chat_id, user_id), bound.ttl);
        let (_, standing) = answer
            .get_or_try_init(|| async {
                let client = Client(bound.client.upgrade().ok_or(NOT_INSTALLED)?, None);
                let member = client.get_chat_member(chat_id, user_id).await?;
                Ok::<_, Error>((Instant::now(), Standing::of(&member)))
            })
            .await?;
        Ok(*standing)
    }

    /// The kept answer for `key`, or an empty one to fill.
    fn answer(&self, key: (i64, i64), ttl: Duration) -> Answer {
        let fresh = |answer: &Answer| answer.get().is_none_or(|(at, _)| at.elapsed() < ttl);
        let mut answers = self.answers();
        if let Some(answer) = answers.get(&key).filter(|answer| fresh(answer)) {
            return answer.clone();
        }
        if answers.len() >= MAX_ANSWERS {
            answers.retain(|_, answer| fresh(answer));
            // A quarter at a time, so a full cache isn't scanned for every new user.
            let mut excess = answers.len().saturating_sub(MAX_ANSWERS / 4 * 3);
            answers.retain(|_, _| {
                let keep = excess == 0;
                excess = excess.saturating_sub(1);
                keep
            });
        }
        let answer = Answer::default();
        answers.insert(key, answer.clone());
        answer
    }

    /// Drops the answer about the member who changed. A request on its way then answers only those already waiting.
    fn forget(&self, change: &ChatMemberUpdated) {
        if let Some(member) = change.new_chat_member.as_ref().or(change.old_chat_member.as_ref()) {
            self.answers().remove(&(change.chat.id, member.user.id));
        }
    }

    fn answers(&self) -> MutexGuard<'_, HashMap<(i64, i64), Answer>> {
        self.0.answers.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl fmt::Debug for AdminsHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdminsHandle").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct Shared {
    bound: OnceLock<Bound>,
    /// By chat and user.
    answers: Mutex<HashMap<(i64, i64), Answer>>,
}

/// What `install` knows and the handle needs.
struct Bound {
    client: Weak<Inner>,
    ttl: Duration,
}

/// Empty while the request is on its way; then when it came and what it said.
type Answer = Arc<OnceCell<(Instant, Standing)>>;

#[derive(Clone, Copy)]
struct Standing {
    owner: bool,
    /// `None` for those who aren't admins.
    rights: Option<ChatPrivileges>,
}

impl Standing {
    fn of(member: &ChatMember) -> Standing {
        match member.status {
            ChatMemberStatus::Owner => Standing::owner(member.privileges.is_some_and(|p| p.is_anonymous)),
            ChatMemberStatus::Administrator => {
                let rights = member.privileges.unwrap_or_else(basic_group_admin);
                Standing { owner: false, rights: Some(rights) }
            }
            _ => Standing { owner: false, rights: None },
        }
    }

    /// Telegram lets an owner do everything, whichever rights it lists for them.
    fn owner(is_anonymous: bool) -> Standing {
        let rights = ChatPrivileges {
            is_anonymous,
            can_promote_members: true,
            can_post_stories: true,
            can_edit_stories: true,
            can_delete_stories: true,
            can_post_messages: true,
            can_edit_messages: true,
            can_manage_topics: true,
            can_manage_direct_messages: true,
            can_manage_tags: true,
            can_send_welcome_messages: true,
            ..basic_group_admin()
        };
        Standing { owner: true, rights: Some(rights) }
    }
}

/// What an admin of a basic group may do; Telegram sends no list for them.
fn basic_group_admin() -> ChatPrivileges {
    ChatPrivileges {
        can_manage_chat: true,
        can_delete_messages: true,
        can_manage_video_chats: true,
        can_restrict_members: true,
        can_change_info: true,
        can_invite_users: true,
        can_pin_messages: true,
        ..ChatPrivileges::default()
    }
}
