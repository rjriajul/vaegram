//! Checks keyboards with `validate` before sending them, and shows the error a keyboard Telegram would refuse gives.

use vaegram::prelude::*;

fn menu() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::default().callback("Buy", "buy:42").row().url("Docs", "https://t.me")
}

#[tokio::main]
async fn main() -> Result<()> {
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
    let app = Client::builder("keyboard_checks", env("VAEGRAM_API_ID").parse().unwrap(), env("VAEGRAM_API_HASH"))
        .bot_token(env("VAEGRAM_BOT_TOKEN"))
        .start()
        .await?;

    // A keyboard that passes `validate` goes out as written; sending checks it again before any request is made.
    app.on_message(filters::command("menu"), |msg| async move {
        let inline = menu();
        inline.validate()?;
        msg.answer("Pick one").reply_markup(inline).await?;

        let reply = ReplyKeyboardMarkup::default().text("Yes").text("No").placeholder("Pick one");
        reply.validate()?;
        msg.answer("Or use the keyboard").reply_markup(reply).await?;
        Ok(())
    });

    // Telegram refuses callback data over 64 bytes; `validate` names the button instead.
    app.on_message(filters::command("bad"), |msg| async move {
        let data = "x".repeat(65);
        let bad = InlineKeyboardMarkup::default().callback("Buy", data.as_str());
        match bad.validate() {
            Ok(()) => {
                msg.answer("The keyboard passed the check.").reply_markup(bad).await?;
            }
            Err(error) => {
                println!("refused: {error}");
                // Sends the same button with data Telegram accepts instead.
                let fixed = InlineKeyboardMarkup::default().callback("Buy", "buy:42");
                msg.answer("That button's data was too long; here it is shortened.").reply_markup(fixed).await?;
            }
        }
        Ok(())
    });

    app.run().await
}
