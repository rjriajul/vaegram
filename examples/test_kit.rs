//! A bot tested with no Telegram and no network: `cargo run --example test_kit`.
//! The same body runs as a `#[tokio::test]`, which is how the crate's own tests use the kit.

use vaegram::Client;
use vaegram::filters;
use vaegram::test::{CallKind, TestMessage};

#[tokio::main]
async fn main() {
    // Requests are answered in the process and recorded; nothing connects, and nothing needs a token.
    let (client, recorder) = Client::recording();

    client.on_message(filters::command("start"), |msg| async move { msg.reply("Welcome!").await });
    client.on_message(
        filters::text() & filters::private(),
        |msg| async move { msg.reply(msg.text().to_uppercase()).await },
    );

    // `feed` hands the update to the handlers and waits until they finish.
    recorder.feed(TestMessage::private(42, "/start")).await;
    assert_eq!(recorder.sent_texts(42), ["Welcome!"]);

    recorder.feed(TestMessage::private(42, "hello")).await;
    assert_eq!(recorder.sent_texts(42), ["Welcome!", "HELLO"]);

    // Every request the client sent is recorded, not only the messages.
    let sends = recorder.calls().iter().filter(|call| matches!(&call.kind, CallKind::SendMessage { .. })).count();
    assert_eq!(sends, 2);

    println!("both updates answered: {:?}", recorder.sent_texts(42));
}
