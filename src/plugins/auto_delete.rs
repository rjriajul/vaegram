//! Keeps groups clean by deleting messages after a while: what the bot sends there, users' commands to it, and any
//! message a handler names.
//!
//! ```no_run
//! use std::time::Duration;
//!
//! use vaegram::plugins::{AutoDelete, AutoDeleteHandle};
//! use vaegram::prelude::*;
//!
//! async fn rules(msg: Message, Dep(auto_delete): Dep<AutoDeleteHandle>) -> Result<()> {
//!     let answer = msg.reply("Be kind.").await?;
//!     // These rules stay longer than the rest of what the bot says.
//!     auto_delete.after(&answer, Duration::from_secs(600))?;
//!     Ok(())
//! }
//!
//! # fn f(client: &Client) -> Result<()> {
//! let minute = Duration::from_secs(60);
//! client.plugin(AutoDelete::new().sent_in_groups(minute).commands(minute))?;
//! let mut router = Router::new();
//! router.message().handle(filters::command("rules"), rules);
//! client.include_router(router);
//! # Ok(()) }
//! ```
//!
//! # Limits
//!
//! - The queue lives in memory. Messages are deleted only while [`run`](crate::Client::run) runs; stopping deletes
//!   nothing early, so the messages waiting then stay in the chat.
//! - Telegram lets a bot delete a message only within 48 hours of its sending, so every delay must be shorter.
//! - A message is deleted on time or up to a second late, so that those due together go in one request.
//! - A delete that fails is not tried again: a message already gone, one the bot has no right to delete and one
//!   that hit any other error are all ignored.
//! - At most 10,000 messages wait. When one more comes, the one due first is deleted early.
//! - Scheduled and business messages are never queued. [`copy_messages`](crate::Client::copy_messages) answers with
//!   ids alone and raw requests show no message, so what they send stays.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

use crate::Client;
use crate::enums::ChatType;
use crate::errors::{Error, Result};
use crate::handlers::UpdateKind;
use crate::plugins::captcha::PREFIX as CAPTCHA_PREFIX;
use crate::plugins::{Gate, Glance, Plugin, Setup};
use crate::types::{Command, InlineAction, Message, ReplyMarkup};

/// The most messages waiting to be deleted.
const MAX_WAITING: usize = 10_000;
/// Telegram refuses to delete a message sent this long ago.
const TELEGRAM_LIMIT: Duration = Duration::from_secs(48 * 60 * 60);

/// The plugin that deletes messages after a while. The [module docs](self) have an example and the limits.
///
/// On its own it deletes only what handlers name through [`AutoDeleteHandle`].
#[must_use = "it does nothing until added with `Client::plugin`"]
pub struct AutoDelete {
    sent_in_groups: Option<Duration>,
    commands: Option<Duration>,
    shared: Arc<Shared>,
}

impl AutoDelete {
    /// A plugin that deletes nothing by itself yet.
    pub fn new() -> Self {
        let shared = Shared { queue: Mutex::default(), changed: Notify::new(), epoch: Instant::now() };
        AutoDelete { sent_in_groups: None, commands: None, shared: Arc::new(shared) }
    }

    /// Deletes what the bot sends in groups and supergroups `delay` after it was sent: replies, forwards and what
    /// other plugins send included, but not a captcha question, which `Captcha` deletes itself. Private chats,
    /// channels and a channel's direct messages are left alone.
    pub fn sent_in_groups(mut self, delay: Duration) -> Self {
        self.sent_in_groups = Some(delay);
        self
    }

    /// Deletes users' commands to this bot in groups and supergroups `delay` after they arrive. The bot needs the
    /// administrator right to delete messages there. A command without `@name` counts as this bot's, as
    /// [`filters::command`](crate::filters::command) reads it. A command that an `ask`, a `listen` or a
    /// conversation takes is not seen.
    pub fn commands(mut self, delay: Duration) -> Self {
        self.commands = Some(delay);
        self
    }

    /// The handle handlers take as `Dep<AutoDeleteHandle>`, for code that needs it outside them.
    pub fn handle(&self) -> AutoDeleteHandle {
        AutoDeleteHandle(self.shared.clone())
    }
}

impl Default for AutoDelete {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for AutoDelete {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AutoDelete")
            .field("sent_in_groups", &self.sent_in_groups)
            .field("commands", &self.commands)
            .finish_non_exhaustive()
    }
}

impl Plugin for AutoDelete {
    fn name(&self) -> &str {
        "auto_delete"
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        for delay in [self.sent_in_groups, self.commands].into_iter().flatten() {
            check(delay)?;
        }
        setup.provide(self.handle());
        if let Some(delay) = self.sent_in_groups {
            let shared = self.shared.clone();
            setup.after_send(move |message| {
                if in_group(message) && !is_captcha_question(message) {
                    shared.delete_after(message, delay);
                }
            });
        }
        if let Some(delay) = self.commands {
            let shared = self.shared.clone();
            setup.gate_for(UpdateKind::Message, move |update: &mut Glance<'_>| {
                // Queued before the handlers run, so one of them can `keep` it.
                if let Some(command) = users_command(update) {
                    shared.queue_after(command, true, delay);
                }
                Gate::pass()
            });
        }
        let shared = self.shared;
        setup.background(move |client| {
            let shared = shared.clone();
            async move { shared.run(client).await }
        });
        Ok(())
    }
}

/// Tells [`AutoDelete`] about single messages. Handlers take it as `Dep<AutoDeleteHandle>`.
#[derive(Clone)]
pub struct AutoDeleteHandle(Arc<Shared>);

impl AutoDeleteHandle {
    /// Deletes `message`, in any kind of chat, once `delay` has passed. It replaces the time the message was due
    /// before. A scheduled or a business message is not queued.
    ///
    /// Fails with [`Error::InvalidArgument`] when `delay` is 48 hours or longer.
    pub fn after(&self, message: &Message, delay: Duration) -> Result<()> {
        check(delay)?;
        self.0.delete_after(message, delay);
        Ok(())
    }

    /// Leaves `message` in the chat, if it was waiting to be deleted.
    pub fn keep(&self, message: &Message) {
        self.0.queue().remove((message.chat.id, message.id));
    }
}

impl fmt::Debug for AutoDeleteHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AutoDeleteHandle").finish_non_exhaustive()
    }
}

fn check(delay: Duration) -> Result<()> {
    if delay >= TELEGRAM_LIMIT {
        return Err(Error::InvalidArgument(
            "Telegram lets a bot delete a message only within 48 hours of its sending: set a shorter delay",
        ));
    }
    Ok(())
}

/// In a group or a supergroup; a channel's direct messages are one person's chat with it.
fn in_group(message: &Message) -> bool {
    matches!(message.chat.kind, ChatType::Group | ChatType::Supergroup) && !message.chat.is_direct_messages
}

/// A question the captcha plugin asked, told by its buttons: the member has to see it to answer.
fn is_captcha_question(message: &Message) -> bool {
    let Some(ReplyMarkup::Inline(keyboard)) = message.reply_markup() else { return false };
    keyboard
        .rows
        .iter()
        .flatten()
        .any(|button| matches!(&button.action, InlineAction::Callback(data) if data.starts_with(CAPTCHA_PREFIX)))
}

/// The message, when it is a command to this bot that someone else wrote in a group. A channel post copied into its
/// discussion group is not one.
fn users_command(update: &Glance<'_>) -> Option<Key> {
    let command = Command::parse(update.text(), "/")?;
    if !matches!(update.chat_type(), Some(ChatType::Group | ChatType::Supergroup))
        || update.is_direct_messages()
        || update.is_outgoing()
        || update.is_automatic_forward()
    {
        return None;
    }
    // The lock is taken only for a command that names a bot.
    if command.bot.is_some() && !command.is_for(update.client().0.me.lock().unwrap().username.as_deref()) {
        return None;
    }
    update.chat_id().zip(update.message_id())
}

/// A message: its chat and its id.
type Key = (i64, i32);

/// The messages waiting. Each comes with whether someone else sent it.
#[derive(Default)]
struct Queue {
    /// Those waiting, the one due first in front.
    order: BTreeSet<(Instant, Key)>,
    /// For each of those, when it is due.
    waiting: HashMap<Key, (Instant, bool)>,
    /// Those a full queue pushed out, to delete now.
    early: Vec<(Key, bool)>,
}

impl Queue {
    fn remove(&mut self, key: Key) {
        if let Some((due, _)) = self.waiting.remove(&key) {
            self.order.remove(&(due, key));
        }
        self.early.retain(|&(early, _)| early != key);
    }

    /// Whether the task has to look again: this one is due before the others, or one is to go now.
    fn insert(&mut self, key: Key, due: Instant, theirs: bool) -> bool {
        self.remove(key);
        if self.waiting.len() >= MAX_WAITING {
            if let Some((_, first)) = self.order.pop_first() {
                let theirs = self.waiting.remove(&first).is_some_and(|(_, theirs)| theirs);
                // This fills up only while no `run` empties it: then the message stays in the chat.
                if self.early.len() < MAX_WAITING {
                    self.early.push((first, theirs));
                }
            }
        }
        self.order.insert((due, key));
        self.waiting.insert(key, (due, theirs));
        !self.early.is_empty() || self.order.first() == Some(&(due, key))
    }

    /// Takes out the messages to delete at `now`.
    fn take_due(&mut self, now: Instant) -> Vec<(Key, bool)> {
        let mut due = std::mem::take(&mut self.early);
        while let Some(&(at, key)) = self.order.first() {
            if at > now {
                break;
            }
            self.order.pop_first();
            if let Some((_, theirs)) = self.waiting.remove(&key) {
                due.push((key, theirs));
            }
        }
        due
    }
}

struct Shared {
    queue: Mutex<Queue>,
    /// Wakes the task when it has to delete something sooner than it knew.
    changed: Notify,
    /// Due times are whole seconds from here, so messages sent close together share one request.
    epoch: Instant,
}

impl Shared {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn delete_after(&self, message: &Message, delay: Duration) {
        // Their ids count apart from the chat's: deleting by one would take another message.
        if message.scheduled || message.business_connection_id.is_some() {
            return;
        }
        self.queue_after((message.chat.id, message.id), !message.outgoing, delay);
    }

    /// `theirs`: whether someone else sent the message.
    fn queue_after(&self, key: Key, theirs: bool, delay: Duration) {
        let since = (Instant::now() + delay).duration_since(self.epoch);
        let seconds = since.as_secs() + u64::from(since.subsec_nanos() > 0);
        let due = self.epoch + Duration::from_secs(seconds);
        let sooner = self.queue().insert(key, due, theirs);
        if sooner {
            self.changed.notify_one();
        }
    }

    /// Deletes each message when it is due. It never returns.
    async fn run(&self, client: Client) {
        loop {
            let (mut due, next) = {
                let mut queue = self.queue();
                let due = queue.take_due(Instant::now());
                (due, queue.order.first().map(|&(at, _)| at))
            };
            if due.is_empty() {
                match next {
                    // Timed out or woken, the queue is read again.
                    Some(at) => {
                        let _ = tokio::time::timeout_at(at, self.changed.notified()).await;
                    }
                    None => self.changed.notified().await,
                }
                continue;
            }
            due.sort_unstable();
            for chat in due.chunk_by(|a, b| a.0.0 == b.0.0) {
                for messages in chat.chunks(100) {
                    delete(&client, messages).await;
                }
            }
        }
    }
}

/// Deletes `messages`, all of one chat, at most 100. Errors are ignored.
async fn delete(client: &Client, messages: &[(Key, bool)]) {
    let Some(&((chat, _), _)) = messages.first() else { return };
    let ids: Vec<i32> = messages.iter().map(|&((_, id), _)| id).collect();
    if client.delete_messages(chat, &ids).await.is_err() {
        // Without the right to delete others' messages the whole request fails: the bot's own must still go.
        let own: Vec<i32> = messages.iter().filter(|(_, theirs)| !theirs).map(|&((_, id), _)| id).collect();
        if !own.is_empty() && own.len() < ids.len() {
            let _ = client.delete_messages(chat, &own).await;
        }
    }
}
