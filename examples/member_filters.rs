//! Greets joins, says goodbye to leaves, and thanks whoever adds the bot, by matching both sides of a member change.

use vaegram::prelude::*;

#[tokio::main]
async fn main() -> Result<()> {
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
    let app = Client::builder("member_filters", env("VAEGRAM_API_ID").parse().unwrap(), env("VAEGRAM_API_HASH"))
        .bot_token(env("VAEGRAM_BOT_TOKEN"))
        .start()
        .await?;

    // In a private chat, a user unblocking the bot also reads as Out to In, so only groups and channels count.
    let added = filters::my_member_change(MemberQuery::Out, MemberQuery::In) & !filters::private();
    app.on_my_chat_member(added, |update| async move {
        update.client().send_message(update.chat.id, "Thanks for adding me!").await?;
        Ok(())
    });
    app.on_chat_member_updated(filters::member_change(MemberQuery::Out, MemberQuery::In), |update| async move {
        let name = update.new_chat_member.as_ref().map(|m| m.user.first_name.as_str()).unwrap_or("someone");
        update.client().send_message(update.chat.id, format!("Welcome, {name}!")).await?;
        Ok(())
    });
    app.on_chat_member_updated(filters::member_change(MemberQuery::In, MemberQuery::Out), |update| async move {
        update.client().send_message(update.chat.id, "See you!").await?;
        Ok(())
    });

    app.run().await
}
