//! The same bot over the Bot API's HTTPS interface instead of MTProto: `cargo run --example bot_api`.

use vaegram::bot_api::{BotApi, raw};
use vaegram::prelude::*;

#[tokio::main]
async fn main() -> Result<()> {
    let token = std::env::var("VAEGRAM_BOT_TOKEN").expect("set VAEGRAM_BOT_TOKEN");

    // The raw layer sends one Bot API method and returns the type generated for its answer.
    let api = BotApi::new(token.clone())?;
    let me = api.invoke(&raw::methods::GetMe {}).await?;
    println!("logged in as @{}", me.username.as_deref().unwrap_or("?"));

    // The client layer: the same handlers, filters and friendly methods as over MTProto. `api_id` and `api_hash`
    // aren't used in this mode, so the builder's are placeholders.
    let app = Client::builder("bot_api_bot", 0, "0").bot_api(token).start().await?;

    app.on_message(filters::command("start"), |msg| async move { msg.reply("Hi from the Bot API.").await });
    app.on_message(filters::text() & filters::private(), |msg| async move { msg.reply(msg.text()).await });

    // `run` takes the updates from `getUpdates`.
    println!("polling for updates");
    app.run().await
}
