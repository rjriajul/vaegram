//! A client in Bot API mode against local HTTP stubs, one module per area, in one program because each program links the
//! whole library again.
#![cfg(feature = "bot-api")]

mod basics;
mod bots;
mod chats;
mod media;
mod messages;
mod nasty_runtime;
mod nasty_updates;
mod polling;
mod spec_bots;
mod spec_chats;
mod spec_edit_media;
mod spec_payments;
mod spec_send;
mod spec_updates;
mod sticker_thumb;
mod webhook;

#[path = "../bot_api_stub/mod.rs"]
mod bot_api_stub;
