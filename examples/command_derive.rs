//! Commands as an enum, parsed by the derive: `cargo run --example command_derive`.

use vaegram::prelude::*;

#[derive(BotCommands, Debug, PartialEq)]
#[command(description = "Commands:")]
enum Cmd {
    /// Start the bot
    Start(Option<String>),
    /// Ban a user, with an optional reason
    #[command(alias = "b")]
    Ban {
        user_id: i64,
        #[command(rest)]
        reason: Option<String>,
    },
    /// Show this help
    #[command(allow_extra)]
    Help,
}

async fn handle(msg: Message) -> Result<()> {
    let cmd = match msg.parse_command::<Cmd>() {
        Ok(cmd) => cmd,
        Err(error) => {
            msg.reply(format!("Can't read that: {error}")).await?;
            return Ok(());
        }
    };
    match cmd {
        Cmd::Start(_) => {
            msg.reply("Welcome!").await?;
        }
        Cmd::Ban { user_id, reason } => {
            msg.reply(format!("Ban {user_id}: {}", reason.as_deref().unwrap_or("no reason"))).await?;
        }
        Cmd::Help => {
            msg.reply(Cmd::descriptions().to_string()).await?;
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
    let app = Client::builder("command_derive_bot", env("VAEGRAM_API_ID").parse().unwrap(), env("VAEGRAM_API_HASH"))
        .bot_token(env("VAEGRAM_BOT_TOKEN"))
        .start()
        .await?;

    // The menu users see when they open the bot's command list; `hide`/`hide_menu` leave a command out of it.
    app.set_bot_commands(Cmd::bot_commands()).await?;

    // `filter` matches every command of the enum before the text is parsed, so other text skips `handle`.
    app.on_message(Cmd::filter(), handle);
    app.run().await
}
