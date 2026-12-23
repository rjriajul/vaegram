//! Sends the bot's errors to its owner on Telegram: what handlers, hooks and plugins returned as `Err`, and panics.
//!
//! ```no_run
//! use vaegram::plugins::ErrorReports;
//! # fn f(client: &vaegram::Client) -> vaegram::Result<()> {
//! let owner_id = 123_456_789;
//! client.plugin(ErrorReports::to(owner_id).ignore(|error| error.is_message_not_modified()))?;
//! # Ok(()) }
//! ```
//!
//! A report names the kind of update, the chat, user and message, the error and the time in UTC. Errors are reported
//! whether or not the bot has an [`on_error`](crate::Client::on_error), which gets them as before. The same error
//! (the kind of update and the error's text without its digits) is reported once in 10 minutes, and its next report
//! says how often it repeated. At most 20 reports go out in an hour; the next one says how many errors were left
//! out. The counts live in memory, so a restart loses them.
//!
//! Limits:
//! - The owner must have started the bot, or Telegram refuses the reports. A report that can't be sent is dropped.
//! - A panic's report names the kind of update and the chat, without the user or message.
//! - A report made as the program ends, such as of an `on_stop` error, may be lost.
//! - An included router with an `on_error` of its own keeps its handlers' errors from this plugin.
//! - [`include_text`](ErrorReports::include_text) covers the errors of message handlers. Those of next-step handlers,
//!   album handlers and another plugin's `outer_middleware` come without the text.
//! - The error's text is sent as it is: keep secrets and private data out of your errors.

use std::collections::{HashMap, VecDeque};
use std::fmt::{self, Write as _};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::time::Instant;

use super::{Plugin, Setup};
use crate::Client;
use crate::enums::{ClientEvent, ParseMode};
use crate::errors::{Error, Result};
use crate::handlers::{HandlerError, Next, UpdateContext, UpdateKind};

const HOUR: Duration = Duration::from_secs(60 * 60);
/// The most reports sent in any hour.
const MAX_PER_HOUR: usize = 20;
/// The most errors whose repeats are counted; past it, the one reported longest ago is forgotten.
const MAX_REMEMBERED: usize = 100;
/// The characters of an error's text that tell it apart from another one.
const KEY_CHARS: usize = 500;
/// The characters of the user's message that [`ErrorReports::include_text`] adds.
const TEXT_CHARS: usize = 200;
/// The most texts of failed messages held until their error is reported.
const MAX_TEXTS: usize = 100;
/// Telegram's limit for a message, in UTF-16 units.
const MESSAGE_UNITS: usize = 4096;

type Ignore = Box<dyn Fn(&Error) -> bool + Send + Sync>;

/// The plugin that sends handler errors and panics to the bot's owner. The [module docs](self) say what is sent.
#[must_use = "a plugin does nothing until it is given to `Client::plugin`"]
pub struct ErrorReports {
    owner: i64,
    repeat_after: Duration,
    include_text: bool,
    ignore: Option<Ignore>,
}

impl fmt::Debug for ErrorReports {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ErrorReports")
            .field("owner", &self.owner)
            .field("repeat_after", &self.repeat_after)
            .field("include_text", &self.include_text)
            .finish_non_exhaustive()
    }
}

impl ErrorReports {
    /// Reports to the chat `owner_id`, usually the owner's user id.
    pub fn to(owner_id: i64) -> Self {
        ErrorReports { owner: owner_id, repeat_after: Duration::from_secs(10 * 60), include_text: false, ignore: None }
    }

    /// How long after a report the same error is only counted. 10 minutes by default.
    pub fn repeat_after(mut self, time: Duration) -> Self {
        self.repeat_after = time;
        self
    }

    /// Adds the first 200 characters of the failed message's text or caption to the report. Left out by default,
    /// since it is the user's.
    pub fn include_text(mut self) -> Self {
        self.include_text = true;
        self
    }

    /// Doesn't report the errors `ignore` returns `true` for. `USER_IS_BLOCKED`, a user who blocked the bot, is never
    /// reported. It doesn't apply to panics.
    pub fn ignore(mut self, ignore: impl Fn(&Error) -> bool + Send + Sync + 'static) -> Self {
        self.ignore = Some(Box::new(ignore));
        self
    }
}

impl Plugin for ErrorReports {
    fn name(&self) -> &str {
        "error_reports"
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        if self.owner == 0 {
            return Err(Error::InvalidArgument("ErrorReports::to needs the owner's user id, not 0"));
        }
        let include_text = self.include_text;
        let reporter = Arc::new(Reporter { settings: self, seen: Mutex::default(), texts: Mutex::default() });
        // Weak: the client keeps the watchers, so a clone of it in there would never be dropped.
        let client = Arc::downgrade(&setup.client().0);
        let (watcher, weak) = (reporter.clone(), client.clone());
        setup.on_error(move |error| {
            if let Some(inner) = weak.upgrade() {
                watcher.error(Client(inner, None), error);
            }
        });
        let watcher = reporter.clone();
        setup.on_event(move |event| {
            let ClientEvent::HandlerPanicked { kind, chat_id, message } = event else { return };
            if let Some(inner) = client.upgrade() {
                let message = message.as_deref().unwrap_or("a panic without a message");
                let source = Source { kind: *kind, chat_id: *chat_id, user_id: None, message_id: None };
                watcher.report(Client(inner, None), source, "Panic", message, None);
            }
        });
        if include_text {
            setup.around_handlers(move |ctx: UpdateContext, next: Next| {
                let reporter = reporter.clone();
                async move { reporter.keep_text(ctx, next).await }
            });
        }
        Ok(())
    }
}

/// The message an error came from: its kind of update, chat and id.
type MessageKey = (UpdateKind, Option<i64>, Option<i32>);

struct Reporter {
    settings: ErrorReports,
    seen: Mutex<Seen>,
    /// The texts of messages whose handler just failed, for [`ErrorReports::include_text`], oldest first.
    texts: Mutex<VecDeque<(MessageKey, String)>>,
}

/// Where the failed update came from.
struct Source {
    kind: UpdateKind,
    chat_id: Option<i64>,
    user_id: Option<i64>,
    message_id: Option<i32>,
}

impl Reporter {
    /// Holds on to the text of a message whose handler fails: the error is reported without it, just after.
    async fn keep_text(&self, ctx: UpdateContext, next: Next) -> Result<()> {
        let kind = ctx.kind();
        let message = ctx.message().and_then(|m| {
            let text = m.content();
            let end = text.char_indices().nth(TEXT_CHARS).map_or(text.len(), |(end, _)| end);
            (end > 0).then(|| ((kind, ctx.chat_id(), Some(m.id)), text[..end].to_owned()))
        });
        let result = next.run(ctx).await;
        if let (Err(_), Some(message)) = (&result, message) {
            let mut texts = self.texts.lock().unwrap_or_else(PoisonError::into_inner);
            if texts.len() == MAX_TEXTS {
                texts.pop_front();
            }
            texts.push_back(message);
        }
        result
    }

    fn error(&self, client: Client, error: &HandlerError) {
        let key = (error.kind, error.chat_id, error.message_id);
        let text = {
            let mut texts = self.texts.lock().unwrap_or_else(PoisonError::into_inner);
            texts.iter().position(|(k, _)| *k == key).and_then(|at| texts.remove(at)).map(|(_, text)| text)
        };
        let HandlerError { kind, chat_id, user_id, message_id, ref error, .. } = *error;
        let ignored = error.is_user_is_blocked() || self.settings.ignore.as_ref().is_some_and(|ignore| ignore(error));
        if !ignored {
            let source = Source { kind, chat_id, user_id, message_id };
            self.report(client, source, "Error", &error.to_string(), text);
        }
    }

    /// Sends the report on a task of its own, unless the error only counts. A failed send is dropped: nothing
    /// reports it, so it can't make another report.
    fn report(&self, client: Client, source: Source, what: &str, error: &str, text: Option<String>) {
        let key = (source.kind, error.chars().filter(|c| !c.is_ascii_digit()).take(KEY_CHARS).collect());
        let admitted = {
            let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
            seen.admit(key, Instant::now(), self.settings.repeat_after)
        };
        let Some((repeats, left_out)) = admitted else { return };
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();

        // Writing into a `String` can't fail.
        let mut report = format!("{what} in a {:?} handler\n", source.kind);
        if let Some(id) = source.chat_id {
            let _ = writeln!(report, "chat: {id}");
        }
        if let Some(id) = source.user_id {
            let _ = writeln!(report, "user: {id}");
        }
        if let Some(id) = source.message_id {
            let _ = writeln!(report, "message: {id}");
        }
        let _ = writeln!(report, "time: {} UTC", utc(now));
        if repeats > 0 {
            let _ = writeln!(report, "Repeats since the last report: {repeats}");
        }
        if left_out > 0 {
            let _ = writeln!(report, "Not reported, over the hourly limit: {left_out}");
        }
        let _ = write!(report, "error: {error}");
        if let Some(text) = text {
            let _ = write!(report, "\ntext: {text}");
        }
        cut(&mut report);

        let owner = self.settings.owner;
        tokio::spawn(async move {
            let _ = client.send_message(owner, report).parse_mode(ParseMode::Disabled).await;
        });
    }
}

/// An error already reported.
struct Entry {
    sent: Instant,
    /// How often it came again since.
    repeats: u32,
}

#[derive(Default)]
struct Seen {
    errors: HashMap<(UpdateKind, String), Entry>,
    /// When the reports of the last hour went out, oldest first.
    sent: VecDeque<Instant>,
    /// Errors not reported because of the hourly limit, and not counted in `errors`.
    left_out: u32,
}

impl Seen {
    /// `Some` when the error is to be reported now, with its repeats and the errors left out since the last report.
    fn admit(&mut self, key: (UpdateKind, String), now: Instant, repeat_after: Duration) -> Option<(u32, u32)> {
        if let Some(entry) = self.errors.get_mut(&key) {
            if now.duration_since(entry.sent) < repeat_after {
                entry.repeats = entry.repeats.saturating_add(1);
                return None;
            }
        }
        while self.sent.front().is_some_and(|&at| now.duration_since(at) >= HOUR) {
            self.sent.pop_front();
        }
        if self.sent.len() >= MAX_PER_HOUR {
            let count = match self.errors.get_mut(&key) {
                Some(entry) => &mut entry.repeats,
                None => &mut self.left_out,
            };
            *count = count.saturating_add(1);
            return None;
        }
        self.sent.push_back(now);
        let repeats = self.errors.insert(key, Entry { sent: now, repeats: 0 }).map_or(0, |old| old.repeats);
        if self.errors.len() > MAX_REMEMBERED {
            let oldest = self.errors.iter().min_by_key(|(_, entry)| entry.sent).map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                self.errors.remove(&oldest);
            }
        }
        Some((repeats, std::mem::take(&mut self.left_out)))
    }
}

/// Cuts `text` to what one message holds.
fn cut(text: &mut String) {
    let mut units = 0;
    let past = text.char_indices().find(|(_, c)| {
        units += c.len_utf16();
        units > MESSAGE_UNITS
    });
    if let Some((end, _)) = past {
        text.truncate(end);
    }
}

/// `seconds` since 1970 as `2000-02-29 12:34:56`.
fn utc(seconds: u64) -> String {
    let (days, time) = (seconds / 86_400, seconds % 86_400);
    // Days to a date, counted in 400-year cycles from 1 March of year 0, so a leap day ends its year.
    let days = days + 719_468;
    let (cycle, day) = (days / 146_097, days % 146_097);
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let day = day - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = year + cycle * 400 + u64::from(month <= 2);
    let (hour, minute, second) = (time / 3600, time / 60 % 60, time % 60);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

#[cfg(test)]
mod tests {
    use super::utc;

    #[test]
    fn utc_dates_cross_leap_days_and_years() {
        assert_eq!(utc(0), "1970-01-01 00:00:00");
        assert_eq!(utc(951_827_696), "2000-02-29 12:34:56");
        assert_eq!(utc(1_735_689_599), "2024-12-31 23:59:59");
    }
}
