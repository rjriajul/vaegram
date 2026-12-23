//! Ignores whoever floods the bot: past a number of updates in a set time, a user's or a chat's further ones reach no
//! handler until the time is over.
//!
//! ```no_run
//! use std::time::Duration;
//!
//! use vaegram::plugins::{FloodLimit, LimitInfo};
//! use vaegram::prelude::*;
//!
//! async fn echo(msg: Message, Dep(limit): Dep<LimitInfo>) -> Result<()> {
//!     msg.reply(format!("You can send {} more right now.", limit.remaining)).await?;
//!     Ok(())
//! }
//!
//! # fn f(client: &Client) -> Result<()> {
//! client.plugin(
//!     FloodLimit::per_user(5)
//!         .per(Duration::from_secs(3))
//!         .on_limit("You're sending too fast. Wait a few seconds.")
//!         .exempt([42]),
//! )?;
//!
//! let mut router = Router::new();
//! router.message().handle(filters::text(), echo);
//! client.include_router(router);
//! # Ok(()) }
//! ```
//!
//! [`FloodLimit`] says what counts. The limits:
//!
//! - In a group where the bot gets every message, every message counts, also one no handler wants.
//! - Updates are counted as they arrive, before every middleware, so a dropped one costs almost nothing. No plugin's
//!   middleware sees it, whatever the order of the plugins. The [gate](super::Setup::gate) of a plugin installed
//!   earlier does.
//! - Install it after [`ForceJoin`](super::ForceJoin), so what that one holds doesn't use up the limit. The first
//!   update of someone unknown still counts, as does any that comes before the check has its answer or once that is
//!   forgotten.
//! - Answers to `ask`, `listen` and conversations are taken before any plugin, so they are neither counted nor
//!   dropped. `on_raw_update` handlers get every update.
//! - An update without the ids a limit counts by passes: an inline query, or a press under an inline message, names no
//!   chat, and an anonymous admin's message names no user.
//! - A notice or an answer to a press that Telegram refuses is not reported, since a flood would repeat the error.
//! - The counts live in memory, for the 10,000 users or chats that started last. A restart forgets them, and past that
//!   number the oldest is forgotten early.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

use super::{Gate, Glance, Plugin, Setup};
use crate::enums::ParseMode;
use crate::errors::{Error, Result};
use crate::handlers::{UpdateContext, UpdateKind};

/// How many windows are kept open at once. One more pushes out the window that opened first.
const MAX_WINDOWS: usize = 10_000;
/// The most characters Telegram shows in the answer to a button press.
const MAX_NOTICE: usize = 200;

/// A plugin that keeps the updates of a user or a chat that sends too many from every handler of the bot.
///
/// The first counted update opens a window, and the limit is how many get through until it closes; dropped ones don't
/// make it longer. A dropped button press is answered, so the button stops loading.
///
/// What counts is what a person sends the bot: new messages (business, guest and ephemeral ones too), button presses
/// and inline queries, each only when the bot has a handler for its kind. An album counts once. Joins, payments and
/// other service messages, channel posts, edits, reactions and every other update always pass, and so do the messages
/// a business account's owner writes in its own chats, and presses of the [`Captcha`](super::Captcha) plugin's
/// buttons when it is installed. Someone who writes as a channel counts as a user with that channel's `-100…` id.
///
/// ```no_run
/// use vaegram::Client;
/// use vaegram::plugins::FloodLimit;
///
/// # fn f(client: &Client) -> vaegram::Result<()> {
/// client.plugin(FloodLimit::per_user_in_chat(5).on_limit("You're sending too fast. Wait a few seconds."))?;
/// # Ok(()) }
/// ```
///
/// A bot can add one limit of each kind, such as [`per_user`](Self::per_user) and [`per_chat`](Self::per_chat). What
/// the first one installed drops doesn't count in the next.
#[derive(Clone, Debug)]
#[must_use = "pass it to `Client::plugin`"]
pub struct FloodLimit {
    scope: Scope,
    limit: u32,
    window: Duration,
    notice: Option<String>,
    exempt: HashSet<i64>,
}

#[derive(Clone, Copy, Debug)]
enum Scope {
    User,
    Chat,
    UserInChat,
}

impl FloodLimit {
    /// Lets `limit` updates of each user through per window, whatever chats they come from.
    pub fn per_user(limit: u32) -> Self {
        FloodLimit::new(Scope::User, limit)
    }

    /// Lets `limit` updates of each chat through per window, whoever sends them.
    pub fn per_chat(limit: u32) -> Self {
        FloodLimit::new(Scope::Chat, limit)
    }

    /// Lets `limit` updates of each user in each chat through per window: what a user sends in one chat doesn't count
    /// in another.
    pub fn per_user_in_chat(limit: u32) -> Self {
        FloodLimit::new(Scope::UserInChat, limit)
    }

    fn new(scope: Scope, limit: u32) -> Self {
        FloodLimit { scope, limit, window: Duration::from_secs(3), notice: None, exempt: HashSet::new() }
    }

    /// Sets how long a window lasts. Default 3 seconds.
    pub fn per(mut self, window: Duration) -> Self {
        self.window = window;
        self
    }

    /// Says `text`, at most 200 characters, once per window when updates start being dropped: as a reply to the
    /// message, or in the answer to the button press. It is sent as plain text. Dropped inline queries and guest and
    /// ephemeral messages get no notice. Without this the bot says nothing.
    pub fn on_limit(mut self, text: impl Into<String>) -> Self {
        self.notice = Some(text.into());
        self
    }

    /// Never counts or drops what these users send. More calls add more users.
    pub fn exempt(mut self, user_ids: impl IntoIterator<Item = i64>) -> Self {
        self.exempt.extend(user_ids);
        self
    }

    /// The window an update counts in. `None` when it passes uncounted.
    fn key(&self, update: &Glance<'_>) -> Option<Key> {
        if !from_a_person(update) {
            return None;
        }
        let sender = match update.kind() {
            // Only a user counts here, not a channel it was written as.
            UpdateKind::EphemeralMessage => update.user_id(),
            // An anonymous admin writes as the chat itself, which names nobody. In a private chat the chat is the user.
            _ => update.sender_id().filter(|&id| id > 0 || Some(id) != update.chat_id()),
        };
        if sender.is_some_and(|id| self.exempt.contains(&id)) {
            return None;
        }
        Some(match self.scope {
            Scope::User => (0, sender?),
            Scope::Chat => (update.chat_id()?, 0),
            Scope::UserInChat => (update.chat_id()?, sender?),
        })
    }
}

impl Plugin for FloodLimit {
    fn name(&self) -> &str {
        match self.scope {
            Scope::User => "flood_limit:user",
            Scope::Chat => "flood_limit:chat",
            Scope::UserInChat => "flood_limit:user_in_chat",
        }
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        if self.limit == 0 {
            return Err(Error::InvalidArgument("a flood limit of 0 lets nothing through: allow at least 1 update"));
        }
        if self.window.is_zero() {
            return Err(Error::InvalidArgument("a flood limit's window is zero: give `per` a longer time"));
        }
        if self.notice.as_ref().is_some_and(|text| text.trim().is_empty() || text.chars().count() > MAX_NOTICE) {
            return Err(Error::InvalidArgument("a flood limit's `on_limit` text must have 1 to 200 characters"));
        }
        // What handlers of uncounted updates get, so a `Dep<LimitInfo>` never fails.
        setup.provide(LimitInfo { remaining: self.limit, reset: Duration::ZERO });
        let limiter = Arc::new(Limiter { settings: self, windows: Mutex::default() });
        setup.gate(move |update: &mut Glance<'_>| limiter.gate(update));
        Ok(())
    }
}

/// How much of its limit the sender of an update has left. Handlers take it as a
/// [`Dep<LimitInfo>`](crate::handlers::Dep).
///
/// An update that isn't counted, such as an exempt user's, comes with the whole limit left. With several limits
/// installed, it is that of the last one that counted the update.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LimitInfo {
    /// How many more updates get through in this window: 0 when this one was the last.
    pub remaining: u32,
    /// How long until the window closes and the count starts again. Zero when the update wasn't counted.
    pub reset: Duration,
}

/// Whether the update is a person writing to the bot, pressing its button or querying it.
fn from_a_person(update: &Glance<'_>) -> bool {
    match update.kind() {
        UpdateKind::Message => {
            !update.is_service() && !update.is_outgoing() && !update.is_channel_post() && !update.is_automatic_forward()
        }
        // The account's owner writes in these chats too. The chat is the customer's, so its id tells them apart.
        UpdateKind::BusinessMessage => !update.is_service() && update.user_id() == update.chat_id(),
        UpdateKind::EphemeralMessage => !update.is_outgoing(),
        // A new member has to get through the captcha however busy the chat is.
        UpdateKind::CallbackQuery => {
            !update.client().is_captcha_press(&String::from_utf8_lossy(update.callback_data()))
        }
        UpdateKind::GuestMessage | UpdateKind::InlineQuery => true,
        _ => false,
    }
}

struct Limiter {
    settings: FloodLimit,
    windows: Mutex<Windows>,
}

impl Limiter {
    /// Counts the update. A dropped one is parsed only when the bot has something to say to it.
    fn gate(self: &Arc<Self>, update: &mut Glance<'_>) -> Gate {
        let Some(key) = self.settings.key(update) else { return Gate::pass() };
        let press = update.kind() == UpdateKind::CallbackQuery;
        let can_tell = self.settings.notice.is_some()
            && (press || matches!(update.kind(), UpdateKind::Message | UpdateKind::BusinessMessage));
        let (album, now) = (update.media_group_id(), Instant::now());
        let verdict = {
            let mut windows = self.windows.lock().unwrap_or_else(PoisonError::into_inner);
            windows.count(&self.settings, key, album, can_tell, now)
        };
        match verdict {
            Verdict::Pass(info) => {
                update.provide(info);
                Gate::pass()
            }
            // Every press gets an answer, or its button goes on loading.
            Verdict::Drop { tell } if tell || press => {
                let limiter = self.clone();
                Gate::answer(move |ctx: UpdateContext| limiter.clone().refuse(ctx, tell))
            }
            Verdict::Drop { .. } => Gate::keep(),
        }
    }

    /// Answers a dropped button press, and gives the notice when it is time to `tell`.
    async fn refuse(self: Arc<Self>, ctx: UpdateContext, tell: bool) -> Result<()> {
        let notice = self.settings.notice.as_deref().filter(|_| tell);
        // Ignored: where the bot can't write or a press is too old, every flood would report the same error.
        let _ = match (ctx.callback_query(), ctx.message(), notice) {
            (Some(press), _, Some(text)) => press.answer().text(text).await,
            (Some(press), _, None) => press.answer().await,
            (None, Some(message), Some(text)) => message.reply(text).parse_mode(ParseMode::Disabled).await.map(drop),
            (None, _, _) => Ok(()),
        };
        Ok(())
    }
}

/// The chat and the user a window counts, 0 for the one its limit leaves out.
type Key = (i64, i64);

enum Verdict {
    Pass(LimitInfo),
    Drop {
        /// This is the window's first drop that can carry the notice.
        tell: bool,
    },
}

struct Window {
    opened: Instant,
    used: u32,
    told: bool,
    /// The last album let through: its other messages pass with it.
    album: Option<i64>,
}

/// The open windows. All last equally long, so the first to open is the first to close.
#[derive(Default)]
struct Windows {
    open: HashMap<Key, Window>,
    order: VecDeque<(Key, Instant)>,
}

impl Windows {
    fn count(&mut self, settings: &FloodLimit, key: Key, album: Option<i64>, can_tell: bool, now: Instant) -> Verdict {
        let age = |opened: Instant| now.saturating_duration_since(opened);
        while self.order.front().is_some_and(|&(_, opened)| age(opened) >= settings.window) {
            self.remove_first();
        }
        if self.open.len() >= MAX_WINDOWS && !self.open.contains_key(&key) {
            self.remove_first();
        }
        let window = self.open.entry(key).or_insert_with(|| {
            self.order.push_back((key, now));
            Window { opened: now, used: 0, told: false, album: None }
        });
        let same_album = album.is_some() && window.album == album;
        if !same_album {
            if window.used >= settings.limit {
                let tell = can_tell && !window.told;
                window.told |= tell;
                return Verdict::Drop { tell };
            }
            window.used += 1;
            window.album = album.or(window.album);
        }
        let reset = settings.window.saturating_sub(age(window.opened));
        Verdict::Pass(LimitInfo { remaining: settings.limit - window.used, reset })
    }

    fn remove_first(&mut self) {
        if let Some((key, _)) = self.order.pop_front() {
            self.open.remove(&key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_table_forgets_the_window_that_opened_first() {
        let settings = FloodLimit::per_user(1);
        let mut windows = Windows::default();
        let now = Instant::now();
        let mut passes = |user| matches!(windows.count(&settings, (0, user), None, true, now), Verdict::Pass(_));
        let users = MAX_WINDOWS as i64;
        assert!((0..users).all(&mut passes));
        assert!(!passes(0), "every window still fits");
        assert!(passes(users));
        assert!(!passes(1), "only the first window made room");
        assert!(passes(0));
        assert_eq!((windows.open.len(), windows.order.len()), (MAX_WINDOWS, MAX_WINDOWS));
    }
}
