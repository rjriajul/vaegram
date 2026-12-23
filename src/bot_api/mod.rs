//! A bot that talks to Telegram through the Bot API over HTTPS (feature `bot-api`), instead of an MTProto session.
//!
//! [`BotApi::invoke`] sends any method of [`raw::methods`]; the answers are the types of [`raw::types`], generated
//! from the Bot API's specification by the `gen` command of `tools/botapi`.
//!
//! [`ClientBuilder::bot_api`](crate::ClientBuilder::bot_api) goes further: a whole [`Client`](crate::Client) over
//! the Bot API, with the same friendly methods, types and handlers as over MTProto. A request it can't map yet
//! fails with [`Unsupported`]. Its updates come from a `getUpdates` poll, or from the bot's webhook through a
//! [`Webhook`].
//!
//! Experimental: it may change in any 0.4.x release. The [`raw`] types and methods follow
//! Telegram's spec and are exempt from semver, as that module says.

pub(crate) mod bridge;
mod client;
pub(crate) mod convert;
mod input_file;
pub(crate) mod media;
mod polling;
pub mod raw;
mod request;
#[cfg(test)]
pub(crate) mod test_api;
pub(crate) mod webhook;

pub(crate) use bridge::Transport;
pub use bridge::Unsupported;
pub use client::{BotApi, BotApiBuilder};
pub use input_file::InputFile;
pub(crate) use media::carried_reply;
pub(crate) use polling::poll;
pub use request::Request;
pub use webhook::{Webhook, WebhookInfo, WebhookResponse};
