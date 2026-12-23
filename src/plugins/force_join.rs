//! Makes users join your channels or groups before the bot serves them. Someone who hasn't gets one message with a
//! button per chat still to join, and an "I joined" button that checks again.
//!
//! ```no_run
//! use vaegram::plugins::ForceJoin;
//! use vaegram::prelude::*;
//!
//! # fn f(client: &Client) -> Result<()> {
//! let join = ForceJoin::new(["@my_channel"]).chat((-1001234567890, "https://t.me/+AbCdEf", "VIP room")).exempt([42]);
//! client.plugin(join)?;
//! # Ok(()) }
//! ```
//!
//! Limits:
//!
//! - Make the bot an administrator of every chat on the list: Telegram may refuse the check otherwise. When a check
//!   fails, whatever the reason (no admin rights, a wrong username), **the user gets through**, so a setup mistake
//!   doesn't lock everyone out of the bot. The error reaches [`Client::on_error`](crate::Client::on_error) once an
//!   hour, not once per update. So does a failure to ask someone to join, as in a group where the bot can't write.
//! - A held update is dropped, `/start` payloads of deep links included: after joining, the user has to send it
//!   again.
//! - Messages, edited messages, button presses and inline queries are checked. Service messages (payments among
//!   them), bots, channel posts and business messages always get through, and so do messages sent as a channel or by
//!   an anonymous admin, presses of `Captcha`'s buttons, and answers that a listener or a conversation is waiting
//!   for.
//! - Only private chats are checked until [`groups`](ForceJoin::groups) turns groups on. Then every message the bot
//!   gets there from someone who hasn't joined is held, so keep the bot's privacy mode on. A button on an inline
//!   message doesn't say where it is, so it is checked only with groups on.
//! - A held update reaches no other plugin's middleware or handlers, whatever the order of the plugins. One that has to
//!   see it, such as a moderation plugin, looks at it in a [gate](Setup::gate) and is installed before this one.
//! - Install it before [`FloodLimit`](super::FloodLimit), so what it holds doesn't use up the limit. The first update
//!   of someone unknown still counts there, as does any that comes before the check has its answer or once that is
//!   forgotten.
//! - A held inline query gets no results, only a button that opens the bot's chat.
//! - Members are remembered ([`remember`](ForceJoin::remember)), so leaving a chat takes that long to be noticed.
//!   Someone found missing stays held for 5 seconds without another check; "I joined" checks at once. A check is
//!   one request per chat, and a second one for each chat the user isn't in.
//! - All of it lives in memory, at most 100,000 entries of a kind, emptied when full. After a restart the "I joined"
//!   button still checks, but the old message stays as it was.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

use crate::Client;
use crate::enums::ChatType;
use crate::errors::{Error, Result};
use crate::filters;
use crate::handlers::{Next, Router, UpdateContext, UpdateKind};
use crate::plugins::{Gate, Glance, Plugin, Setup};
use crate::types::{
    CallbackQuery, InlineKeyboardButton, InlineKeyboardMarkup, InlineQuery, InlineQueryResult,
    InlineQueryResultsButton, PeerRef,
};

/// The callback data of the "I joined" button.
const CHECK: &str = "vg:force_join:check";
/// How often one user is told to join in one chat.
const PROMPT_EVERY: Duration = Duration::from_secs(30);
/// How long a user found missing isn't checked again.
const ABSENT_FOR: Duration = Duration::from_secs(5);
/// The longest alert Telegram shows, in characters.
const MAX_ALERT: usize = 200;
/// How often a failing check is reported.
const REPORT_EVERY: Duration = Duration::from_secs(60 * 60);
/// The most entries each of the plugin's lists holds; a full one is emptied.
const MAX_ENTRIES: usize = 100_000;

/// A channel or group [`ForceJoin`] asks users to join: a public one from its `@username` or `t.me` link, a private
/// one from `(chat_id, invite_link, title)`.
#[derive(Debug, Clone)]
pub struct RequiredChat {
    chat: PeerRef,
    link: String,
    title: String,
}

impl From<&str> for RequiredChat {
    fn from(public: &str) -> Self {
        let chat = PeerRef::from(public);
        let (link, title) = match &chat {
            PeerRef::Username(name) if is_username(name) => (format!("https://t.me/{name}"), format!("@{name}")),
            // Left empty for `install` to refuse, with the way to name such a chat.
            _ => (String::new(), String::new()),
        };
        RequiredChat { chat, link, title }
    }
}

impl From<String> for RequiredChat {
    fn from(public: String) -> Self {
        public.as_str().into()
    }
}

impl<L: Into<String>, T: Into<String>> From<(i64, L, T)> for RequiredChat {
    fn from((chat_id, invite_link, title): (i64, L, T)) -> Self {
        RequiredChat { chat: PeerRef::Id(chat_id), link: invite_link.into(), title: title.into() }
    }
}

impl RequiredChat {
    /// Whether the chat can be checked and can have a button.
    fn is_usable(&self) -> bool {
        match self.chat {
            PeerRef::Id(id) => {
                let link = self.link.starts_with("https://") || self.link.starts_with("tg://");
                id < 0 && link && !self.title.is_empty()
            }
            _ => !self.link.is_empty(),
        }
    }
}

fn is_username(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// The plugin that makes users join chats first. The [module docs](self) have an example and its limits.
#[derive(Debug)]
#[must_use = "a plugin does nothing until it is added with `Client::plugin`"]
pub struct ForceJoin {
    chats: Vec<RequiredChat>,
    exempt: HashSet<i64>,
    groups: bool,
    remember: Duration,
    text: String,
    join_button: String,
    joined_button: String,
    not_yet: String,
    welcome: String,
    not_yours: String,
    inline_button: String,
}

impl ForceJoin {
    /// Requires membership of all of `chats`: public ones as `@username`, private ones as
    /// `(chat_id, invite_link, title)`. [`chat`](Self::chat) adds more, of either sort.
    pub fn new<C: Into<RequiredChat>>(chats: impl IntoIterator<Item = C>) -> Self {
        ForceJoin {
            chats: chats.into_iter().map(Into::into).collect(),
            exempt: HashSet::new(),
            groups: false,
            remember: Duration::from_secs(10 * 60),
            text: "Join these chats to use the bot, then press “I joined”.".into(),
            join_button: "Join".into(),
            joined_button: "I joined".into(),
            not_yet: "You haven't joined all the chats yet.".into(),
            welcome: "Thanks for joining. Send your message again.".into(),
            not_yours: "This button is for someone else.".into(),
            inline_button: "Join to use this bot".into(),
        }
    }

    /// Requires one more chat.
    pub fn chat(mut self, chat: impl Into<RequiredChat>) -> Self {
        self.chats.push(chat.into());
        self
    }

    /// Never checks these users, such as the bot's owners.
    pub fn exempt(mut self, user_ids: impl IntoIterator<Item = i64>) -> Self {
        self.exempt.extend(user_ids);
        self
    }

    /// Checks users in groups too. Off unless called with `true`.
    pub fn groups(mut self, groups: bool) -> Self {
        self.groups = groups;
        self
    }

    /// How long a user found in every chat isn't checked again; 10 minutes unless set. Zero checks every time.
    pub fn remember(mut self, remember: Duration) -> Self {
        self.remember = remember;
        self
    }

    /// The message that asks a user to join, sent with the client's parse mode.
    pub fn text(mut self, text: impl Into<String>) -> Self {
        self.text = text.into();
        self
    }

    /// The word before a chat's name on its button: `Join` in "Join @my_channel".
    pub fn join_button(mut self, text: impl Into<String>) -> Self {
        self.join_button = text.into();
        self
    }

    /// The button that checks again: "I joined".
    pub fn joined_button(mut self, text: impl Into<String>) -> Self {
        self.joined_button = text.into();
        self
    }

    /// The alert for a button pressed while a chat is still to be joined, at most 200 characters.
    pub fn not_yet(mut self, text: impl Into<String>) -> Self {
        self.not_yet = text.into();
        self
    }

    /// What the message is changed to once the user has joined, at most 200 characters.
    pub fn welcome(mut self, text: impl Into<String>) -> Self {
        self.welcome = text.into();
        self
    }

    /// The alert for someone pressing the "I joined" button of another user's message, at most 200 characters.
    pub fn not_yours(mut self, text: impl Into<String>) -> Self {
        self.not_yours = text.into();
        self
    }

    /// The button above the empty results of a held inline query, which opens the bot's chat.
    pub fn inline_button(mut self, text: impl Into<String>) -> Self {
        self.inline_button = text.into();
        self
    }
}

impl Plugin for ForceJoin {
    fn name(&self) -> &str {
        "force_join"
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        if self.chats.is_empty() {
            return Err(Error::InvalidArgument("give ForceJoin at least one chat"));
        }
        if !self.chats.iter().all(RequiredChat::is_usable) {
            return Err(Error::InvalidArgument(
                "give ForceJoin a public chat as @username, and a private one as (negative chat id, https:// invite \
                 link, title)",
            ));
        }
        let alerts = [&self.not_yet, &self.welcome, &self.not_yours];
        if !alerts.iter().all(|text| (1..=MAX_ALERT).contains(&text.chars().count())) {
            return Err(Error::InvalidArgument("give each of ForceJoin's alerts 1 to 200 characters"));
        }
        let door = Arc::new(Door { settings: self, memory: Mutex::default() });
        let kinds =
            [UpdateKind::Message, UpdateKind::EditedMessage, UpdateKind::CallbackQuery, UpdateKind::InlineQuery];
        for kind in kinds {
            let door = door.clone();
            setup.gate_for(kind, move |update: &mut Glance<'_>| door.gate(update));
        }
        let mut router = Router::new();
        router.on_callback_query(filters::data(CHECK), move |press| door.clone().joined(press));
        setup.include_router(router).stop();
        Ok(())
    }
}

/// The installed plugin: its settings and what it remembers.
struct Door {
    settings: ForceJoin,
    memory: Mutex<Memory>,
}

#[derive(Default)]
struct Memory {
    /// Users found in every chat, and when.
    members: HashMap<i64, Instant>,
    /// Users found missing from a chat: when, and the places of those chats in the settings.
    absent: HashMap<i64, (Instant, Vec<usize>)>,
    /// Users told to join, by chat and user, and when.
    told: HashMap<(i64, i64), Instant>,
    /// The messages sent to ask for it, by chat and message id, and whom each one asked.
    prompts: HashMap<(i64, i32), i64>,
    /// When a failing check was last reported.
    reported: Option<Instant>,
}

fn put<K: Eq + Hash, V>(map: &mut HashMap<K, V>, key: K, value: V) {
    if map.len() >= MAX_ENTRIES {
        map.clear();
    }
    map.insert(key, value);
}

impl Memory {
    fn remembers(&self, user: i64, remember: Duration) -> bool {
        self.members.get(&user).is_some_and(|at| at.elapsed() < remember)
    }

    /// The chats `user` was found missing from a moment ago.
    fn still_absent(&self, user: i64) -> Option<&[usize]> {
        self.absent.get(&user).filter(|(at, _)| at.elapsed() < ABSENT_FOR).map(|(_, missing)| missing.as_slice())
    }

    /// Whether `user` was asked to join in `chat_id` a moment ago.
    fn just_told(&self, chat_id: i64, user: i64) -> bool {
        self.told.get(&(chat_id, user)).is_some_and(|at| at.elapsed() < PROMPT_EVERY)
    }
}

impl Door {
    /// What is known already is decided here, so the gates after this one, such as a flood limit's, never count what
    /// it holds. The rest gets to [`guard`](Self::guard).
    fn gate(self: &Arc<Self>, update: &Glance<'_>) -> Gate {
        if update.callback_data() == CHECK.as_bytes() {
            // Forgotten as the press arrives: what the user sends right after it waits for a new answer.
            if let Some(user) = update.user_id() {
                self.memory().absent.remove(&user);
            }
            return Gate::pass();
        }
        let Some(user) = self.checked_user(update) else { return Gate::pass() };
        let missing = {
            let memory = self.memory();
            if memory.remembers(user, self.settings.remember) {
                return Gate::pass();
            }
            let missing = memory.still_absent(user);
            // Nothing is left to say to this message.
            if missing.is_some()
                && matches!(update.kind(), UpdateKind::Message | UpdateKind::EditedMessage)
                && update.chat_id().is_some_and(|chat_id| memory.just_told(chat_id, user))
            {
                return Gate::keep();
            }
            missing.map(<[usize]>::to_vec)
        };
        let door = self.clone();
        match missing {
            Some(missing) => Gate::answer(move |ctx: UpdateContext| door.clone().refuse(user, ctx, missing.clone())),
            None => Gate::check(move |ctx: UpdateContext, next: Next| door.clone().guard(user, ctx, next)),
        }
    }

    /// Asks `user`, known to be missing from these chats, to join.
    async fn refuse(self: Arc<Self>, user: i64, ctx: UpdateContext, missing: Vec<usize>) -> Result<()> {
        let held = self.hold(&ctx, user, &missing).await;
        self.report(held.err())
    }

    /// Hands the update on when `user` may use the bot, and asks them to join when not.
    async fn guard(self: Arc<Self>, user: i64, ctx: UpdateContext, next: Next) -> Result<()> {
        // Only the parsed update tells this. A bot can't join.
        let from_bot = ctx.message().and_then(|m| m.from_user.as_ref()).is_some_and(|sender| sender.is_bot);
        // Asked again: an update before this one may have found the user joined meanwhile.
        if from_bot || self.memory().remembers(user, self.settings.remember) {
            return next.run(ctx).await;
        }
        let known = self.memory().still_absent(user).map(<[usize]>::to_vec);
        let (missing, problem) = match known {
            Some(missing) => (missing, None),
            None => {
                let (missing, problem) = self.missing(ctx.client(), user).await;
                if !missing.is_empty() {
                    put(&mut self.memory().absent, user, (Instant::now(), missing.clone()));
                }
                (missing, problem)
            }
        };
        if missing.is_empty() {
            if problem.is_none() {
                self.remember(user);
            }
            next.run(ctx).await?;
        } else if let Err(error) = self.hold(&ctx, user, &missing).await {
            return self.report(Some(error));
        }
        self.report(problem)
    }

    /// The user to check before the update goes on; `None` when it goes on unchecked.
    fn checked_user(&self, update: &Glance<'_>) -> Option<i64> {
        let groups = self.settings.groups;
        let covers = |kind: ChatType| match kind {
            ChatType::Private | ChatType::Bot => true,
            ChatType::Channel => false,
            _ => groups,
        };
        let covered = match update.event::<InlineQuery>() {
            Some(query) => query.chat_type.is_none_or(covers),
            // A press on an inline message doesn't say where it is.
            None => update.chat_type().map_or(groups, covers),
        };
        // A service message can be a payment, which must reach the bot. A business account's chats aren't the bot's.
        if !covered || update.is_outgoing() || update.is_service() || update.is_business() {
            return None;
        }
        // A member proves to be human before joining anything.
        if update.client().is_captcha_press(&String::from_utf8_lossy(update.callback_data())) {
            return None;
        }
        update.user_id().filter(|user| !self.settings.exempt.contains(user))
    }

    /// The places in the settings of the chats `user` isn't in, and the first check that failed; a failed one counts
    /// as joined.
    async fn missing(&self, client: &Client, user: i64) -> (Vec<usize>, Option<Error>) {
        let mut missing = Vec::new();
        let mut problem = None;
        for (place, required) in self.settings.chats.iter().enumerate() {
            match client.get_chat_member(required.chat.clone(), user).await {
                // `is_member` holds for a restricted user still in the chat, not for one who left or is banned.
                Ok(member) if !member.is_member => missing.push(place),
                Ok(_) => {}
                Err(error) => {
                    problem.get_or_insert(error);
                }
            }
        }
        (missing, problem)
    }

    /// Answers a held update with the way in.
    async fn hold(&self, ctx: &UpdateContext, user: i64, missing: &[usize]) -> Result<()> {
        if let Some(query) = ctx.event::<InlineQuery>() {
            let button = InlineQueryResultsButton::start(self.settings.inline_button.as_str(), "join");
            return query.answer(Vec::<InlineQueryResult>::new()).cache_time(0).personal().button(button).await;
        }
        // An answer that fails, as for a press that expired, still leaves the user to be told.
        let answered = match ctx.callback_query() {
            Some(press) => press.answer().text(self.settings.not_yet.as_str()).alert().await,
            None => Ok(()),
        };
        self.ask(ctx, user, missing).await.and(answered)
    }

    /// Sends the message with the chats to join, unless `user` was just sent it in this chat.
    async fn ask(&self, ctx: &UpdateContext, user: i64, missing: &[usize]) -> Result<()> {
        // A press on an inline message has no chat to write to.
        let Some(chat_id) = ctx.chat_id() else { return Ok(()) };
        if !self.tell(chat_id, user) {
            return Ok(());
        }
        let text = self.settings.text.as_str();
        let prompt = match ctx.message() {
            Some(message) => message.answer(text),
            None => ctx.client().send_message(chat_id, text),
        };
        match prompt.reply_markup(self.keyboard(missing)).await {
            Ok(sent) => {
                put(&mut self.memory().prompts, (sent.chat.id, sent.id), user);
                Ok(())
            }
            Err(error) => {
                self.memory().told.remove(&(chat_id, user));
                Err(error)
            }
        }
    }

    fn keyboard(&self, missing: &[usize]) -> InlineKeyboardMarkup {
        let join = missing.iter().map(|&place| {
            let required = &self.settings.chats[place];
            let label = format!("{} {}", self.settings.join_button, required.title);
            vec![InlineKeyboardButton::url(label, required.link.as_str())]
        });
        let check = vec![InlineKeyboardButton::callback(self.settings.joined_button.as_str(), CHECK)];
        InlineKeyboardMarkup::new(join.chain([check]))
    }

    /// The "I joined" button.
    async fn joined(self: Arc<Self>, press: CallbackQuery) -> Result<()> {
        let user = press.from_user.id;
        let settings = &self.settings;
        let message = press.chat().map(|chat| chat.id).zip(press.message_id());
        // `None` for a message this run didn't send, as after a restart or with made-up data: it isn't edited.
        let asked = message.and_then(|message| self.memory().prompts.get(&message).copied());
        if asked.is_some_and(|asked| asked != user) {
            return press.answer().text(settings.not_yours.as_str()).alert().await;
        }
        self.memory().absent.remove(&user);
        let (missing, problem) = self.missing(press.client(), user).await;
        if !missing.is_empty() {
            press.answer().text(settings.not_yet.as_str()).alert().await?;
            return self.report(problem);
        }
        if problem.is_none() {
            self.remember(user);
        }
        // Taken out, so a second press that arrives meanwhile doesn't edit again.
        if message.is_some_and(|message| self.memory().prompts.remove(&message).is_some()) {
            press.answer().await?;
            let no_buttons = InlineKeyboardMarkup::default();
            press.edit_message_text(settings.welcome.as_str()).reply_markup(no_buttons).await?;
        } else {
            press.answer().text(settings.welcome.as_str()).alert().await?;
        }
        self.report(problem)
    }

    fn memory(&self) -> MutexGuard<'_, Memory> {
        self.memory.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn remember(&self, user: i64) {
        put(&mut self.memory().members, user, Instant::now());
    }

    /// Whether `user` is due the message that asks them to join in `chat_id`, counting this one.
    fn tell(&self, chat_id: i64, user: i64) -> bool {
        let mut memory = self.memory();
        if memory.just_told(chat_id, user) {
            return false;
        }
        put(&mut memory.told, (chat_id, user), Instant::now());
        true
    }

    /// `Err` with `problem` when none was reported for an hour.
    fn report(&self, problem: Option<Error>) -> Result<()> {
        let Some(problem) = problem else { return Ok(()) };
        let mut memory = self.memory();
        if memory.reported.is_some_and(|at| at.elapsed() < REPORT_EVERY) {
            return Ok(());
        }
        memory.reported = Some(Instant::now());
        Err(problem)
    }
}
