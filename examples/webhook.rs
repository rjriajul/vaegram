//! A bot that takes its updates from a webhook instead of polling: `cargo run --example webhook`.
//!
//! Telegram posts to a public HTTPS URL on port 443, 80, 88 or 8443, so keep this behind a reverse proxy that
//! terminates TLS, register the proxy's URL, and bind the server where only the proxy reaches it.

use vaegram::prelude::*;

#[tokio::main]
async fn main() -> Result<()> {
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
    let app = Client::builder("webhook_bot", 0, "0").bot_api(env("VAEGRAM_BOT_TOKEN")).start().await?;

    app.on_message(filters::text(), |msg| async move { msg.reply(msg.text()).await });

    // The receiver checks the secret token Telegram sends with every request; `register` sets it for the webhook.
    let webhook = app.webhook(env("VAEGRAM_WEBHOOK_SECRET"))?;
    webhook.register(env("VAEGRAM_WEBHOOK_URL")).await?;
    webhook.serve("0.0.0.0:8080").await
}
