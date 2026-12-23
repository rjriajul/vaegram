//! Inline menus: a tree of pages whose buttons run a handler, open a submenu or go back, changing the message in
//! place.
//!
//! Build a [`Menu`] page by page and install the root with [`Menus`]. A press of a handler button runs its handler
//! with a [`MenuPress`] available as a `Dep<MenuPress>`; a submenu or back button edits the message to that page.
//!
//! ```no_run
//! use vaegram::plugins::{Menu, MenuPress, Menus};
//! use vaegram::prelude::*;
//!
//! async fn save(query: CallbackQuery, Dep(press): Dep<MenuPress>) -> Result<()> {
//!     query.answer().text(format!("Saved {}", press.payload())).await?;
//!     press.refresh().await
//! }
//!
//! # fn f(client: &Client) -> Result<()> {
//! let about = Menu::new("about").text("A bot made with vaegram").back("< Back");
//! let main = Menu::new("main")
//!     .text("Pick one")
//!     .auto_answer(false)
//!     .payload("Save", "draft", save)
//!     .row()
//!     .submenu("About", about);
//!
//! client.plugin(Menus::new(main.clone()))?;
//! client.on_message(filters::command("start"), move |msg| {
//!     let main = main.clone();
//!     async move { msg.reply("Pick one").reply_markup(main.keyboard()?).await }
//! });
//! # Ok(()) }
//! ```
//!
//! # Limits
//!
//! - Nothing is stored per chat, so menus sent before a restart keep working. A button's page, position and payload
//!   are in its callback data, `vg:menus:<root>/<page>/<position>/<payload>`, which Telegram limits to 64 bytes: keep
//!   ids and payloads short.
//! - A button is found by its position, so one sent by an older version of the menu can run what took its place;
//!   [`Menu::fingerprint`] prevents that.
//! - Anyone who can reach the bot can run any handler in the tree with made-up data, in private chats too, without ever
//!   having been sent the menu. Keep an admin menu to its admins with [`Menus::only`]. In a menu for everyone, check
//!   `query.from_user.id` in every handler that isn't.
//! - A page with a text can only be shown on a text message, not in place of a photo's caption.

mod page;
mod press;

pub use self::page::Menu;
pub use self::press::MenuPress;

use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;

use self::page::Resolved;
use self::press::show;
use super::{Plugin, Setup};
use crate::dispatcher::router::Target;
use crate::errors::{Error, Result};
use crate::filters;
use crate::handlers::{BoxFuture, Router, UpdateContext};

/// Adds an inline [`Menu`] to a bot, with [`Client::plugin`](crate::Client::plugin).
///
/// Presses the menu owns never reach the bot's own handlers; all others pass. A bot can have several menus, each with
/// a root id of its own: the plugin's name is `menus:<root id>`.
///
/// Installing checks the whole tree. It fails when a page id contains `/` or appears twice, the root has a
/// [`back`](Menu::back) button, or Telegram would refuse a button, such as one with over 64 bytes of callback data.
///
/// Finish the menu before installing it, and keep a clone to send its [`keyboard`](Menu::keyboard): the plugin keeps
/// the pages as they are now, so a button added to a clone later isn't known to it.
///
/// Without [`only`](Self::only), anyone who can reach the bot can run every handler of the menu.
#[must_use = "a menu does nothing until it is installed with Client::plugin"]
pub struct Menus {
    menu: Menu,
    name: String,
    only: Option<HashSet<i64>>,
    only_alert: String,
}

impl Menus {
    /// The plugin for the menu with the root page `menu`.
    pub fn new(menu: Menu) -> Self {
        Menus { name: format!("menus:{}", menu.id()), menu, only: None, only_alert: "This menu isn't for you.".into() }
    }

    /// Lets only the users with these ids use the menu, such as the bot's admins. A press by anyone else runs no
    /// handler and shows no page: they get [an alert](Self::only_alert). With no ids, nobody can use it; calling it
    /// again replaces the ids. An [`extra`](Menu::extra) button with callback data isn't covered, since the bot's own
    /// handlers get its presses.
    pub fn only(mut self, ids: impl IntoIterator<Item = i64>) -> Self {
        self.only = Some(ids.into_iter().collect());
        self
    }

    /// The alert for a press by someone [`only`](Self::only) keeps out, 1 to 200 characters.
    pub fn only_alert(mut self, text: impl Into<String>) -> Self {
        self.only_alert = text.into();
        self
    }
}

impl fmt::Debug for Menus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Menus").field("menu", &self.menu).finish_non_exhaustive()
    }
}

impl Plugin for Menus {
    fn name(&self) -> &str {
        &self.name
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        if !(1..=200).contains(&self.only_alert.chars().count()) {
            return Err(Error::InvalidArgument("give a menu's only_alert 1 to 200 characters"));
        }
        self.menu.validate()?;
        self.menu.mark_installed();
        // Decided on what Telegram sent, so any other press passes the menu without being parsed for it.
        let own = filters::data_prefix(self.menu.prefix());
        let menus = Arc::new(self);
        let press = move |ctx: UpdateContext| Box::pin(pressed(menus.clone(), ctx)) as BoxFuture;
        let mut router = Router::new();
        router.callback_query().route(own, Target::Handle(Arc::new(press)));
        setup.include_router(router).stop();
        Ok(())
    }
}

/// Handles a press of one of the menu's buttons.
async fn pressed(menus: Arc<Menus>, mut ctx: UpdateContext) -> Result<()> {
    // The route gets presses alone.
    let Some(query) = ctx.callback_query() else { return Ok(()) };
    if menus.only.as_ref().is_some_and(|ids| !ids.contains(&query.from_user.id)) {
        return query.answer().text(menus.only_alert.as_str()).alert().await;
    }
    // A press from while the bot was down can't be answered any more, but still counts: a failed answer is reported
    // after the work, unless that failed too.
    match menus.menu.resolve(&query.data) {
        Ok(Resolved::Handler { page, payload, handler }) => {
            let answered = if menus.menu.auto_answers() { query.answer().await } else { Ok(()) };
            let press = MenuPress::new(page, payload, query.clone());
            ctx.provide(press);
            handler(ctx).await.and(answered)
        }
        Ok(Resolved::Show(page)) => {
            let answered = query.answer().await;
            show(&page, query).await.and(answered)
        }
        Err(error) => {
            // No handler gets this press, so without an answer here the button would keep loading.
            let _ = query.answer().await;
            Err(error)
        }
    }
}
