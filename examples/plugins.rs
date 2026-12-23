//! A bot built mostly from plugins: a menu, a flood limit, a daily message, error reports, and one plugin of its own.
//!
//! Run with `--features plugins` and `VAEGRAM_API_ID`, `VAEGRAM_API_HASH`, `VAEGRAM_BOT_TOKEN` and `OWNER_ID` (your
//! user id) set. Send the bot `/start`.

use std::time::Duration;

use vaegram::handlers::{Next, UpdateContext};
use vaegram::plugins::{ErrorReports, FloodLimit, Menu, MenuPress, Menus, Plugin, Scheduler, Setup, SuggestCommand};
use vaegram::prelude::*;

/// Answers nobody but the owner while the bot is being worked on.
struct Maintenance {
    owner: i64,
    on: bool,
}

impl Plugin for Maintenance {
    fn name(&self) -> &str {
        "maintenance"
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        if !self.on {
            return Ok(());
        }
        let owner = self.owner;
        setup.outer_middleware(move |ctx: UpdateContext, next: Next| async move {
            if ctx.user_id() == Some(owner) {
                return next.run(ctx).await;
            }
            // A private chat has its user's id, which is positive.
            if let Some(msg) = ctx.message().filter(|msg| msg.chat.id > 0) {
                msg.reply("The bot is being worked on. Come back soon.").await?;
            }
            Ok(())
        });
        Ok(())
    }
}

async fn save(query: CallbackQuery, Dep(press): Dep<MenuPress>) -> Result<()> {
    query.answer().text(format!("Saved {}.", press.payload())).await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
    let owner: i64 = env("OWNER_ID").parse().expect("OWNER_ID is a number");
    let app = Client::builder("plugins_bot", env("VAEGRAM_API_ID").parse().unwrap(), env("VAEGRAM_API_HASH"))
        .bot_token(env("VAEGRAM_BOT_TOKEN"))
        .start()
        .await?;

    let about = Menu::new("about").text("A bot made of plugins.").back("« Back");
    let menu = Menu::new("main")
        .text("Pick one")
        // `save` answers the press itself.
        .auto_answer(false)
        .payload("Save", "a note", save)
        .row()
        .submenu("About", about);

    // In the order their middleware sees an update: errors of everything after it reach the first one.
    app.plugin(ErrorReports::to(owner))?;
    app.plugin(Maintenance { owner, on: std::env::var_os("MAINTENANCE").is_some() })?;
    app.plugin(FloodLimit::per_user(5).per(Duration::from_secs(3)).on_limit("Slow down a little."))?;
    app.plugin(Menus::new(menu.clone()))?;
    app.plugin(SuggestCommand::new(["start"]))?;
    app.plugin(Scheduler::new().daily("09:00", 0, "hello", move |client: Client| async move {
        client.send_message(owner, "Good morning! The bot is running.").await
    }))?;

    app.on_message(filters::command("start"), move |msg| {
        let menu = menu.clone();
        async move { msg.reply("Pick one").reply_markup(menu.keyboard()?).await }
    });

    app.run().await
}
