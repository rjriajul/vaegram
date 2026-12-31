//! `SuggestCommand`: a typo gets the closest command, everything else gets silence.
#![cfg(feature = "plugins")]

use std::time::Duration;

use vaegram::commands::{
    BotCommands, CommandDescription, CommandDescriptions, CommandParseError, name_matches, parse_header,
};
use vaegram::filters::{self, Filter, HasText};
use vaegram::plugins::SuggestCommand;
use vaegram::prelude::*;
use vaegram::test::{CallRecorder, TestBuilder, TestChat, TestMessage, TestUser};
use vaegram::types::BotCommand;

/// A bot with three shown commands, a hidden one and two aliases outside the menu.
enum Cmd {
    Start,
    Ban,
    Help,
    Debug,
}

static SHOWN: [CommandDescription; 3] = [
    CommandDescription::new("/", "start", "Start the bot"),
    CommandDescription::new("/", "ban", "Ban a user"),
    CommandDescription::new("/", "help", "Show this help"),
];

impl BotCommands for Cmd {
    fn parse(text: &str, bot_username: Option<&str>) -> std::result::Result<Self, CommandParseError> {
        let command = parse_header(text, &["/"], bot_username)?;
        if name_matches(command.name, "start") {
            Ok(Cmd::Start)
        } else if name_matches(command.name, "ban") || name_matches(command.name, "b") {
            Ok(Cmd::Ban)
        } else if name_matches(command.name, "help") || name_matches(command.name, "assist") {
            Ok(Cmd::Help)
        } else if name_matches(command.name, "debug") {
            Ok(Cmd::Debug)
        } else {
            Err(CommandParseError::UnknownCommand(command.name.to_owned()))
        }
    }

    fn filter<T: HasText>() -> Filter<T> {
        filters::command(["start", "ban", "b", "help", "assist", "debug"])
    }

    fn bot_commands() -> Vec<BotCommand> {
        SHOWN.iter().map(|d| BotCommand::new(d.command.as_ref(), d.description.as_ref())).collect()
    }

    fn descriptions() -> CommandDescriptions {
        CommandDescriptions::new(&SHOWN)
    }
}

fn bot(plugin: SuggestCommand) -> (Client, CallRecorder) {
    let (client, recorder) = TestBuilder::new().bot(7, Some("my_bot")).recording();
    client.plugin(plugin).unwrap();
    (client, recorder)
}

/// Feeds a message and fails if it takes 5 seconds: a test client answers at once.
async fn feed(recorder: &CallRecorder, message: TestMessage) {
    tokio::time::timeout(Duration::from_secs(5), recorder.feed(message)).await.expect("it hung");
}

/// What the bot answers to `text` in the private chat with a new user.
async fn answers(plugin: SuggestCommand, texts: &[&str]) -> Vec<String> {
    let (_client, recorder) = bot(plugin);
    for text in texts {
        feed(&recorder, TestMessage::private(42, *text)).await;
    }
    recorder.sent_texts(42)
}

#[tokio::test]
async fn a_typo_names_the_closest_command_without_case() {
    let sent = answers(SuggestCommand::of::<Cmd>(), &["/hlep", "/starrt", "/ba", "/HLEP@My_Bot"]).await;
    assert_eq!(sent, ["Did you mean /help?", "Did you mean /start?", "Did you mean /ban?", "Did you mean /help?"]);
}

#[tokio::test]
async fn the_bound_is_two_edits_for_long_names_and_one_below() {
    let sent = answers(SuggestCommand::of::<Cmd>(), &["/banq", "/banxy", "/hexx", "/hexxx"]).await;
    assert_eq!(sent, ["Did you mean /ban?", "Did you mean /help?"]);
}

#[tokio::test]
async fn known_commands_non_commands_and_far_or_short_input_get_nothing() {
    let texts = ["/help", "/ban", "/b", "/debug", "/usr/bin", "/helo@other_bot", "hlep", "/q", "/zzzzzz"];
    assert!(answers(SuggestCommand::of::<Cmd>(), &texts).await.is_empty());
    // Close only to a hidden command and to an alias.
    assert!(answers(SuggestCommand::of::<Cmd>(), &["/deubg", "/assit"]).await.is_empty());
}

#[tokio::test]
async fn a_tie_keeps_the_earlier_name_and_a_listed_name_is_no_typo() {
    let plugin = SuggestCommand::new(["abcz", "abcy"]);
    assert_eq!(answers(plugin, &["/abcx", "/ABCY"]).await, ["Did you mean /abcz?"]);
}

#[tokio::test]
async fn a_message_a_handler_took_gets_no_suggestion() {
    let (client, recorder) = bot(SuggestCommand::new(["help"]));
    client.on_message(filters::command("hlep"), |msg| async move { msg.reply("mine").await });
    feed(&recorder, TestMessage::private(42, "/hlep")).await;
    assert_eq!(recorder.sent_texts(42), ["mine"]);
}

#[tokio::test]
async fn a_group_is_answered_only_when_the_command_names_this_bot() {
    let (_client, recorder) = bot(SuggestCommand::of::<Cmd>().text(|command| format!("try /{command}")));
    let chat = TestChat::supergroup(5);
    let id = chat.id();
    for text in ["/strat", "/strat@other_bot", "/strat@my_bot"] {
        feed(&recorder, TestMessage::in_chat(chat.clone(), TestUser::new(42), text)).await;
    }
    assert_eq!(recorder.sent_texts(id), ["try /start"]);
}

#[tokio::test]
async fn a_name_with_a_slash_or_an_empty_list_is_refused() {
    let (client, _recorder) = Client::recording();
    assert!(client.plugin(SuggestCommand::new(["/start"])).is_err());
    assert!(client.plugin(SuggestCommand::new(Vec::<String>::new())).is_err());
}
