//! The plugins, one module each, in one program because each program links the whole library again. `basics` covers what
//! every plugin builds on.

mod admins;
mod albums;
mod auto_delete;
mod basics;
mod broadcast;
mod calls;
mod captcha;
mod error_reports;
mod flood_limit;
mod force_join;
mod i18n;
mod menus;
mod pager;
mod scheduler;
mod sessions;
mod suggest_command;

#[cfg(feature = "bot-api")]
#[path = "../bot_api_stub/mod.rs"]
mod bot_api_stub;
