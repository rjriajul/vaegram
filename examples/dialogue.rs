//! A two-step form kept as a dialogue: `/signup` asks for a name, then an age, and `/cancel` clears it part-way.
//! The state lives in memory; `JsonFileStorage` (feature `dialogue-json`) would keep it across a restart.

use std::time::Duration;

use vaegram::dialogue::{Dialogue, DialogueMemoryStorage, DialogueRouter};
use vaegram::prelude::*;

#[derive(Clone)]
enum Signup {
    Name,
    Age { name: String },
}

#[tokio::main]
async fn main() -> Result<()> {
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
    let app = Client::builder("dialogue_bot", env("VAEGRAM_API_ID").parse().unwrap(), env("VAEGRAM_API_HASH"))
        .bot_token(env("VAEGRAM_BOT_TOKEN"))
        .start()
        .await?;

    let mut signup = DialogueRouter::new("signup", DialogueMemoryStorage::new()).timeout(Duration::from_secs(600));

    // While the form is under way: `/cancel` clears it from any step. Before it starts there is nothing to clear.
    signup.on_message(filters::any_state(), filters::command("cancel"), |msg, dlg: Dialogue<Signup>| async move {
        dlg.clear().await?;
        msg.reply("Cancelled.").await?;
        Ok(())
    });
    signup.on_message(filters::no_state(), filters::command("signup"), |msg, dlg: Dialogue<Signup>| async move {
        dlg.set(Signup::Name).await?;
        msg.reply("What's your name?").await?;
        Ok(())
    });

    let asked_name = filters::state(|s: &Signup| matches!(s, Signup::Name));
    signup.on_message(asked_name, filters::text(), |msg, dlg: Dialogue<Signup>| async move {
        dlg.set(Signup::Age { name: msg.text().to_owned() }).await?;
        msg.reply("How old are you?").await?;
        Ok(())
    });

    let asked_age = filters::state(|s: &Signup| matches!(s, Signup::Age { .. }));
    signup.on_message(asked_age, filters::text(), |msg, dlg: Dialogue<Signup>| async move {
        let Ok(age) = msg.text().trim().parse::<u8>() else {
            msg.reply("Send your age as a number.").await?;
            return Ok(());
        };
        let Some(Signup::Age { name }) = dlg.state() else { return Ok(()) };
        dlg.clear().await?;
        msg.reply(format!("Welcome, {name} ({age})!")).await?;
        Ok(())
    });

    // Updates no step takes go on to the handlers after this one, as if the dialogue weren't there.
    app.include_router(signup.into_router());
    app.run().await
}
