//! Answers a mistyped command with the one it probably meant, such as "Did you mean /start?".
//!
//! ```no_run
//! use vaegram::plugins::SuggestCommand;
//! use vaegram::prelude::*;
//!
//! # fn f(client: &Client) -> Result<()> {
//! client.on_message(filters::command(["start", "help"]), |msg| async move { msg.reply("Hi!").await });
//! client.plugin(SuggestCommand::new(["start", "help"]))?;
//! # Ok(()) }
//! ```
//!
//! Limits:
//!
//! - It speaks only when no handler took the message, so a catch-all message handler keeps it silent.
//! - In groups and channels it answers only a command that names this bot, such as `/strat@my_bot`.
//! - Only `/` starts a command.
//! - The typed name needs two characters or more, and must be within two edits of a command of four or more
//!   characters, or one edit of a shorter one. Of two equally close commands the one listed first wins.

use std::fmt;
use std::sync::{Arc, PoisonError};

use crate::commands::{BotCommands, CommandParseError, parse_header};
use crate::enums::{ChatType, ParseMode};
use crate::errors::{Error, Result};
use crate::filters;
use crate::plugins::{Plugin, Setup};
use crate::types::{Message, Update};

/// The plugin that answers a mistyped command. The [module docs](self) have an example.
#[must_use = "a plugin does nothing until it is added with `Client::plugin`"]
pub struct SuggestCommand {
    /// Command names without the prefix, in the order that breaks ties.
    names: Vec<String>,
    /// Whether the text is a command nobody has, so there is something to suggest.
    unknown: fn(&str, Option<&str>) -> bool,
    text: Box<dyn Fn(&str) -> String + Send + Sync>,
}

impl SuggestCommand {
    /// Suggests among these command names, written without `/`.
    pub fn new<S: Into<String>>(names: impl IntoIterator<Item = S>) -> Self {
        SuggestCommand {
            names: names.into_iter().map(Into::into).collect(),
            unknown: |_, _| true,
            text: Box::new(|command| format!("Did you mean /{command}?")),
        }
    }

    /// Suggests among the menu commands of `C`, its [`bot_commands`](BotCommands::bot_commands). Hidden commands and
    /// aliases are never suggested, and text that `C` parses as one of its own gets no answer.
    pub fn of<C: BotCommands>() -> Self {
        let mut plugin = SuggestCommand::new(C::bot_commands().into_iter().map(|command| command.command));
        plugin.unknown = |text, me| matches!(C::parse(text, me), Err(CommandParseError::UnknownCommand(_)));
        plugin
    }

    /// Sets the answer, made from the suggested command's name without `/`. It is sent as plain text.
    pub fn text(mut self, text: impl Fn(&str) -> String + Send + Sync + 'static) -> Self {
        self.text = Box::new(text);
        self
    }

    /// The answer to `message`, when it is a mistyped command this bot should speak up about.
    fn answer(&self, message: &Message, me: Option<&str>) -> Option<String> {
        // Refuses a command meant for another bot.
        let command = parse_header(message.content(), &["/"], me).ok()?;
        let private = matches!(message.chat.kind, ChatType::Private | ChatType::Bot);
        if (!private && command.bot.is_none()) || !(self.unknown)(message.content(), me) {
            return None;
        }
        closest(command.name, &self.names).map(|name| (self.text)(name))
    }
}

impl fmt::Debug for SuggestCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SuggestCommand").field("names", &self.names).finish_non_exhaustive()
    }
}

impl Plugin for SuggestCommand {
    fn name(&self) -> &str {
        "suggest_command"
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        if self.names.is_empty() {
            return Err(Error::InvalidArgument("give SuggestCommand at least one command name"));
        }
        if !self.names.iter().all(|name| is_name(name)) {
            return Err(Error::InvalidArgument(
                "a command name is 1 to 32 letters, digits or underscores, without the `/`",
            ));
        }
        let plugin = Arc::new(self);
        // Decided on what Telegram sent, so a message that is no command isn't kept for this.
        let command = filters::text_starts_with("/") & filters::incoming();
        setup.on_unhandled(command, move |update: Update| {
            let plugin = plugin.clone();
            async move {
                let Update::Message(message) = update else { return Ok(()) };
                let me = message.client().0.me.lock().unwrap_or_else(PoisonError::into_inner).username.clone();
                if let Some(text) = plugin.answer(&message, me.as_deref()) {
                    message.reply(text).parse_mode(ParseMode::Disabled).await?;
                }
                Ok::<(), Error>(())
            }
        });
        Ok(())
    }
}

fn is_name(name: &str) -> bool {
    !name.is_empty() && name.chars().count() <= 32 && name.chars().all(|c| c.is_alphanumeric() || c == '_')
}

/// The name in `names` that `typed` probably meant, or `None` when nothing is close or `typed` is one of them.
/// Names are compared without case, in any script.
fn closest<'a>(typed: &str, names: &'a [String]) -> Option<&'a str> {
    if typed.chars().count() < 2 {
        return None;
    }
    let typed: Vec<char> = typed.chars().flat_map(char::to_lowercase).collect();
    let mut best: Option<(usize, &str)> = None;
    for name in names {
        let limit = if name.chars().count() >= 4 { 2 } else { 1 };
        let lowered: Vec<char> = name.chars().flat_map(char::to_lowercase).collect();
        // An edit changes the length by at most one, so a bigger gap can't be within the limit.
        if typed.len().abs_diff(lowered.len()) > limit {
            continue;
        }
        let distance = distance(&typed, &lowered);
        // A known command that no handler took is no typo.
        if distance == 0 {
            return None;
        }
        if distance <= limit && best.is_none_or(|(best, _)| distance < best) {
            best = Some((distance, name));
        }
    }
    best.map(|(_, name)| name)
}

/// The Levenshtein distance between two names, one unit per insertion, deletion or substitution. Works on two rows
/// of `b`'s length, not a whole matrix.
fn distance(a: &[char], b: &[char]) -> usize {
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    let mut current = vec![0; b.len() + 1];
    for (i, a) in a.iter().enumerate() {
        current[0] = i + 1;
        for (j, b) in b.iter().enumerate() {
            let edit = previous[j] + usize::from(a != b);
            current[j + 1] = edit.min(previous[j + 1] + 1).min(current[j] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[b.len()]
}
