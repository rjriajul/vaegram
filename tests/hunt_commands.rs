//! The command text users really send: other bots' mentions, casing, whitespace, deep links, captions, and every
//! setting `#[derive(BotCommands)]` takes.
#![cfg(feature = "macros")]

use std::error::Error as _;
use std::time::Duration;

use vaegram::commands::{
    CommandParseError, parse_arg, parse_header, parse_header_unchecked, parse_opt_arg, parse_opt_rest, parse_rest,
    split_args, split_args_rest,
};
use vaegram::prelude::*;
use vaegram::test::{CallRecorder, TestBuilder, TestChat, TestMessage, TestUser};
use vaegram::types::BotCommandScope;

/// Every setting the derive takes, on one enum: the menu, the help text, the filter and `parse` all read it.
#[derive(BotCommands, Debug, PartialEq)]
#[command(description = "Commands:", prefixes = ["/", "!"], crate = "::vaegram")]
enum Cmd {
    /// Start the bot
    Start(Option<String>),
    /// Ban a user, with an optional reason
    #[command(alias = "b", aliases = ["Kick", "ban_user"])]
    Ban {
        user_id: i64,
        #[command(rest)]
        reason: Option<String>,
    },
    /// Repeat the text
    Echo(#[command(rest)] String),
    /// Mute a user for some minutes
    Mute(i64, Option<u32>),
    /// Set your age
    SetAge(u8),
    /// Roll dice, like 2d6
    #[command(parse_with = dice, aliases = ["r"], hide_aliases)]
    Roll(u8, u8),
    /// Show this help
    #[command(description = "Show help", allow_extra)]
    Help,
    /// Admin only: out of the menu and the help
    #[command(hide)]
    DebugDiag(String),
    /// In the help text, out of the menu
    #[command(hide_menu)]
    Version,
    /// Check the bot
    #[command(ephemeral)]
    Status,
}

/// A custom parser, as `parse_with` takes one.
fn dice(text: &str) -> Result<(u8, u8), String> {
    let (count, sides) = text.split_once('d').ok_or("write it as NdM, like 2d6")?;
    Ok((count.parse().map_err(|_| "bad count")?, sides.parse().map_err(|_| "bad sides")?))
}

/// One prefix, given with the singular `prefix` setting.
#[derive(BotCommands, Debug, PartialEq)]
#[command(prefix = "!", hide_menu)]
enum Bang {
    Go(u8),
}

/// The same prefix, with `case_sensitive`: `/Go` is not `/go`.
#[derive(BotCommands, Debug, PartialEq)]
#[command(prefix = "!", case_sensitive, hide_menu)]
enum Exact {
    Go,
}

/// Telegram's longest command name: 32 characters of `a-z`, `0-9` and `_`.
#[derive(BotCommands, Debug, PartialEq)]
#[command(hide_menu)]
enum Limits {
    #[command(rename = "abcdefghijklmnopqrstuvwxyz_12345")]
    Max,
}

/// A rename rule each, all out of the menu so their names need no description.
#[derive(BotCommands, Debug, PartialEq)]
#[command(rename_rule = "lowercase", hide_menu)]
enum LowerRule {
    SetAge,
}

#[derive(BotCommands, Debug, PartialEq)]
#[command(rename_rule = "UPPERCASE", hide_menu)]
enum UpperRule {
    SetAge,
}

#[derive(BotCommands, Debug, PartialEq)]
#[command(rename_rule = "PascalCase", hide_menu)]
enum PascalRule {
    SetAge,
}

#[derive(BotCommands, Debug, PartialEq)]
#[command(rename_rule = "camelCase", hide_menu)]
enum CamelRule {
    SetAge,
    HttpStatus,
}

#[derive(BotCommands, Debug, PartialEq)]
#[command(rename_rule = "SCREAMING_SNAKE_CASE", hide_menu)]
enum ScreamingRule {
    SetAge,
}

#[derive(BotCommands, Debug, PartialEq)]
#[command(rename_rule = "identity", hide_menu)]
enum IdentityRule {
    SetAge,
}

/// A variant and a field named with raw identifiers: the derive reads past the `r#`.
#[allow(non_camel_case_types)]
#[derive(BotCommands, Debug, PartialEq)]
#[command(rename_rule = "identity", hide_menu)]
enum RawIdent {
    r#type,
    Go { r#type: u8 },
}

/// The bot's username in these tests.
const ME: &str = "our_bot";

fn parse(text: &str) -> Result<Cmd, CommandParseError> {
    Cmd::parse(text, Some(ME))
}

fn error(text: &str) -> String {
    parse(text).unwrap_err().to_string()
}

/// Runs `f` and fails if it takes 5 seconds: a test client answers at once.
async fn soon<T>(f: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), f).await.expect("it hung")
}

/// Feeds `text` from user 42 in the private chat with them.
async fn say(recorder: &CallRecorder, text: &str) {
    soon(recorder.feed(TestMessage::private(42, text))).await;
}

#[test]
fn a_mention_must_name_this_bot_in_any_case() {
    assert_eq!(parse("/start@our_bot").unwrap(), Cmd::Start(None));
    assert_eq!(parse("/start@Our_Bot").unwrap(), Cmd::Start(None));
    assert_eq!(parse("/START@OUR_BOT ref").unwrap(), Cmd::Start(Some("ref".into())));
    for text in ["/start@other_bot", "/start@other_bot payload", "/start@our_botx", "/start@our_bot@x"] {
        assert!(matches!(parse(text), Err(CommandParseError::WrongBot(_))), "{text}");
    }
    // Usernames are ASCII, so a Cyrillic `о` makes another name, not our bot's in another script.
    assert!(matches!(parse("/start@our_b\u{043E}t"), Err(CommandParseError::WrongBot(bot)) if bot == "our_b\u{043E}t"));
    assert!(matches!(parse("/start@\u{212A}our_bot"), Err(CommandParseError::WrongBot(_))));
    // Before the client knows its username a bare command parses and any mention is refused.
    assert_eq!(Cmd::parse("/start", None).unwrap(), Cmd::Start(None));
    assert!(matches!(Cmd::parse("/start@our_bot", None), Err(CommandParseError::WrongBot(_))));
}

#[test]
fn a_command_must_start_the_text() {
    for text in [" /start", "\n/start", "\t/start", "hello /start", "\u{200b}/start", "/", "/ start", "start"] {
        assert!(matches!(parse(text), Err(CommandParseError::NotACommand)), "{text:?}");
    }
    // Punctuation right after the name ends it, so the name is not a command.
    for text in ["/usr/bin/python3:", "/start:", "/start,now", "/start.now"] {
        assert!(matches!(parse(text), Err(CommandParseError::NotACommand)), "{text:?}");
    }
    // Only the first word is the command; a command later in the text is just an argument.
    assert_eq!(parse("/start /help").unwrap(), Cmd::Start(Some("/help".into())));
}

#[test]
fn an_empty_mention_names_no_bot() {
    // `/start@` has no name after the `@`. It is not ours, so nothing may take it as this bot's command.
    let err = parse("/start@").unwrap_err();
    assert_eq!(err.to_string(), "the command is for @");
    assert!(matches!(err, CommandParseError::WrongBot(bot) if bot.is_empty()));
    assert!(matches!(parse("/start@@our_bot"), Err(CommandParseError::WrongBot(_))));
    assert!(matches!(parse("/@our_bot"), Err(CommandParseError::NotACommand)));
    assert!(matches!(parse("/@"), Err(CommandParseError::NotACommand)));
    assert!(matches!(Cmd::parse("/start@", None), Err(CommandParseError::WrongBot(_))));
}

#[test]
fn arguments_split_on_any_whitespace() {
    assert_eq!(parse("/ban\t42").unwrap(), Cmd::Ban { user_id: 42, reason: None });
    assert_eq!(parse("/ban\t42\n\nspam  bot").unwrap(), Cmd::Ban { user_id: 42, reason: Some("spam  bot".into()) });
    assert_eq!(parse("/mute 5\t30").unwrap(), Cmd::Mute(5, Some(30)));
    assert_eq!(parse("/mute\n5\r\n30 ").unwrap(), Cmd::Mute(5, Some(30)));
    // Only the text around an argument is trimmed; whitespace inside it stays.
    assert_eq!(parse("/echo a\nb").unwrap(), Cmd::Echo("a\nb".into()));
    assert_eq!(parse("/echo   hello\tworld  ").unwrap(), Cmd::Echo("hello\tworld".into()));
    assert_eq!(parse("/start\n\nref_1\n").unwrap(), Cmd::Start(Some("ref_1".into())));
}

#[test]
fn missing_arguments_say_which_one_is_missing() {
    assert_eq!(error("/ban"), "expected at least 1 argument, got 0");
    assert_eq!(error("/ban   \n"), "expected at least 1 argument, got 0");
    assert_eq!(error("/echo \t\n"), "expected at least 1 argument, got 0");
    assert_eq!(error("/set_age"), "expected at least 1 argument, got 0");
    assert_eq!(error("/status now"), "expected at most 0 arguments, got 1");
    assert_eq!(error("/mute 5 x"), "invalid argument 2: invalid digit found in string");
    assert!(matches!(parse("/ban ok"), Err(CommandParseError::InvalidArgument { index: 0, field: "user_id", .. })));
    // A `#[command(rest)]` field takes the rest of the text, whatever its whitespace, so this one succeeds.
    assert_eq!(parse("/ban 42 ok extra").unwrap(), Cmd::Ban { user_id: 42, reason: Some("ok extra".into()) });
}

#[test]
fn numbers_out_of_range_name_the_field() {
    assert_eq!(error("/set_age 256"), "invalid argument: number too large to fit in target type");
    assert_eq!(error("/set_age -1"), "invalid argument: invalid digit found in string");
    assert_eq!(error("/ban 9223372036854775808"), "invalid user_id: number too large to fit in target type");
    assert_eq!(error("/ban -9223372036854775809"), "invalid user_id: number too small to fit in target type");
    assert_eq!(error("/mute 5 4294967296"), "invalid argument 2: number too large to fit in target type");
    assert_eq!(error("/mute 5 -1"), "invalid argument 2: invalid digit found in string");
    assert!(matches!(parse("/set_age 255").unwrap(), Cmd::SetAge(255)));
    // The number types' own syntax, not the command's: leading zeros and a leading plus parse.
    assert_eq!(parse("/set_age 030").unwrap(), Cmd::SetAge(30));
    assert_eq!(parse("/set_age +31").unwrap(), Cmd::SetAge(31));
}

#[test]
fn unicode_and_emoji_arguments_survive_whole() {
    assert_eq!(parse("/start Привет 👋").unwrap(), Cmd::Start(Some("Привет 👋".into())));
    assert_eq!(parse("/echo 世界 🌍  x").unwrap(), Cmd::Echo("世界 🌍  x".into()));
    assert_eq!(parse("/ban 42 Спам 🚫 бот").unwrap(), Cmd::Ban { user_id: 42, reason: Some("Спам 🚫 бот".into()) });
    assert_eq!(parse("/echo 👨‍👩‍👧‍👦").unwrap(), Cmd::Echo("👨‍👩‍👧‍👦".into()));
    // A zero-width space is not whitespace in Rust's terms, so it stays in the argument.
    assert_eq!(parse("/echo a\u{200b}b").unwrap(), Cmd::Echo("a\u{200b}b".into()));
}

#[test]
fn quoted_arguments_are_left_as_typed() {
    // Telegram hands the text over as the sender typed it, so the quotes stay; nothing here unquotes.
    assert_eq!(parse("/ban 42 \"spam bot\"").unwrap(), Cmd::Ban { user_id: 42, reason: Some("\"spam bot\"".into()) });
    assert_eq!(parse("/echo 'a b'").unwrap(), Cmd::Echo("'a b'".into()));
    assert_eq!(error("/ban \"42\" 1"), "invalid user_id: invalid digit found in string");
}

#[test]
fn deep_link_payloads_arrive_whole() {
    // t.me/bot?start=<payload> arrives as `/start <payload>`; the payload is up to 64 base64url characters.
    assert_eq!(parse("/start eyJmb28iOiJiYXIifQ").unwrap(), Cmd::Start(Some("eyJmb28iOiJiYXIifQ".into())));
    assert_eq!(parse("/start AAAA-_9").unwrap(), Cmd::Start(Some("AAAA-_9".into())));
    assert_eq!(parse("/start -_-_").unwrap(), Cmd::Start(Some("-_-_".into())));
    let longest = "a".repeat(64);
    assert_eq!(parse(&format!("/start {longest}")).unwrap(), Cmd::Start(Some(longest.clone())));
    assert_eq!(parse(&format!("/start@our_bot {longest}")).unwrap(), Cmd::Start(Some(longest)));
    // A deep link with no payload, or with only whitespace after the command.
    assert_eq!(parse("/start").unwrap(), Cmd::Start(None));
    assert_eq!(parse("/start  \n").unwrap(), Cmd::Start(None));
}

#[tokio::test]
async fn the_filter_takes_what_parse_reads_in_private_chats_and_groups() {
    let (client, recorder) = TestBuilder::new().bot(7, Some(ME)).recording();
    client.on_message(Cmd::filter(), |msg| async move {
        let answer = match msg.parse_command::<Cmd>() {
            Ok(cmd) => format!("{cmd:?}"),
            Err(err) => format!("error: {err}"),
        };
        msg.reply(answer).await
    });

    for text in [
        "/start ref_42",
        "/START@OUR_BOT",
        "/start@other_bot", // another bot's: dropped before the handler
        "!ban 7",           // the second prefix
        "/kick 7",          // an alias, in another case
        "/ban_user 9 flood",
        "/r 2d6",          // a hidden alias still parses
        "/debug_diag a b", // #[hide]: parsed, never shown
        "/version",        // #[hide_menu]
        "/nope",           // no command of the set
        "hello",           // not a command
        "/ban x",          // matches, bad argument
        "/start@",         // no bot named
        "/start@OUR_BOT extra words",
    ] {
        say(&recorder, text).await;
    }

    // Other chat kinds read commands the same way.
    let group = TestChat::group(5);
    let group_id = group.id();
    let user = TestUser::new(42);
    for text in ["/start@our_bot hi", "/mute 5 30", "/start@other_bot"] {
        soon(recorder.feed(TestMessage::in_chat(group.clone(), user.clone(), text))).await;
    }

    assert_eq!(
        recorder.sent_texts(42),
        [
            "Start(Some(\"ref_42\"))",
            "Start(None)",
            "Ban { user_id: 7, reason: None }",
            "Ban { user_id: 7, reason: None }",
            "Ban { user_id: 9, reason: Some(\"flood\") }",
            "Roll(2, 6)",
            "DebugDiag(\"a b\")",
            "Version",
            "error: invalid user_id: invalid digit found in string",
            "Start(Some(\"extra words\"))",
        ]
    );
    assert_eq!(recorder.sent_texts(group_id), ["Start(Some(\"hi\"))", "Mute(5, Some(30))"]);
}

#[tokio::test]
async fn a_command_in_a_forum_topic_is_read_like_any_other() {
    let (client, recorder) = TestBuilder::new().bot(7, Some(ME)).recording();
    client.on_message(Cmd::filter(), |msg| async move { msg.reply(format!("{:?}", msg.parse_command::<Cmd>())).await });

    let forum = TestChat::supergroup(77).forum(true);
    let chat_id = forum.id();
    soon(recorder.feed(TestMessage::in_chat(forum.clone(), TestUser::new(42), "/mute 5 30").thread_id(3))).await;
    soon(recorder.feed(TestMessage::in_chat(forum, TestUser::new(42), "/start ref").thread_id(3))).await;
    assert_eq!(recorder.sent_texts(chat_id), ["Ok(Mute(5, Some(30)))", "Ok(Start(Some(\"ref\")))"]);
}

#[tokio::test]
async fn a_prefix_and_exact_case_reach_the_filter() {
    let (client, recorder) = TestBuilder::new().bot(7, Some(ME)).recording();
    client.on_message(Bang::filter(), |msg| async move {
        let seen = format!("{:?} {:?}", msg.parse_command::<Bang>(), msg.command_with_prefixes(&["!"]).map(|c| c.name));
        msg.reply(seen).await
    });
    for text in ["!go 5", "/go 5", "!Go 5"] {
        say(&recorder, text).await;
    }
    // The prefix and the name are read as typed: `!Go` is `go` in another case, which this set takes.
    assert_eq!(recorder.sent_texts(42), ["Ok(Go(5)) Some(\"go\")", "Ok(Go(5)) Some(\"Go\")"]);

    let (client, recorder) = TestBuilder::new().bot(7, Some(ME)).recording();
    client.on_message(
        Exact::filter(),
        |msg| async move { msg.reply(format!("{:?}", msg.parse_command::<Exact>())).await },
    );
    for text in ["!go", "!Go"] {
        say(&recorder, text).await;
    }
    assert_eq!(recorder.sent_texts(42), ["Ok(Go)"]);
}

#[tokio::test]
async fn names_longer_than_32_characters_never_reach_the_handler() {
    let longest = "abcdefghijklmnopqrstuvwxyz_12345";
    assert_eq!(longest.len(), 32);
    assert_eq!(Limits::parse(&format!("/{longest}"), None).unwrap(), Limits::Max);
    assert_eq!(Limits::parse(&format!("/{longest}@our_bot"), Some(ME)).unwrap(), Limits::Max);
    // 33 characters is past Telegram's limit, so the text is no command at all, not an unknown one.
    assert!(matches!(Limits::parse(&format!("/{longest}6"), None), Err(CommandParseError::NotACommand)));

    let (client, recorder) = TestBuilder::new().bot(7, Some(ME)).recording();
    client.on_message(Limits::filter(), |msg| async move {
        msg.reply(format!("{:?}", msg.parse_command::<Limits>())).await
    });
    soon(recorder.feed(TestMessage::private(42, format!("/{longest}")))).await;
    soon(recorder.feed(TestMessage::private(42, format!("/{longest}6")))).await;
    assert_eq!(recorder.sent_texts(42), ["Ok(Max)"]);
}

#[tokio::test]
async fn a_set_that_answers_any_bot_uses_a_text_filter() {
    // `parse_header_unchecked` takes any mention, and its doc says such a set needs a filter that doesn't read
    // mentions, because the command filters drop another bot's command first.
    let command = parse_header_unchecked("/x@anybot now", &["/"]).unwrap();
    assert_eq!((command.name, command.bot, command.rest()), ("x", Some("anybot"), "now"));
    assert!(matches!(
        parse_header("/x@anybot", &["/"], Some(ME)),
        Err(CommandParseError::WrongBot(bot)) if bot == "anybot"
    ));

    let (client, recorder) = TestBuilder::new().bot(7, Some(ME)).recording();
    client.on_message(filters::text_starts_with("/x"), |msg| async move {
        let answer = match parse_header_unchecked(msg.caption().unwrap_or_else(|| msg.text()), &["/"]) {
            Ok(command) => format!("any-bot {} {}", command.name, command.bot.unwrap_or("-")),
            Err(err) => format!("error: {err}"),
        };
        msg.reply(answer).await
    });
    say(&recorder, "/x@anybot now").await;
    say(&recorder, "x@anybot").await;
    assert_eq!(recorder.sent_texts(42), ["any-bot x anybot"]);
}

#[test]
fn every_attribute_shows_up_where_documented() {
    let menu = Cmd::bot_commands();
    let rows: Vec<(&str, &str, bool)> =
        menu.iter().map(|c| (c.command.as_str(), c.description.as_str(), c.is_ephemeral)).collect();
    assert_eq!(
        rows,
        [
            ("start", "Start the bot", false),
            ("ban", "Ban a user, with an optional reason", false),
            ("echo", "Repeat the text", false),
            ("mute", "Mute a user for some minutes", false),
            ("set_age", "Set your age", false),
            ("roll", "Roll dice, like 2d6", false),
            ("help", "Show help", false),
            ("status", "Check the bot", true),
        ]
    );
    assert_eq!(Cmd::bot_commands_for(&BotCommandScope::AllPrivateChats), menu);

    let help = Cmd::descriptions().to_string();
    assert_eq!(
        help,
        "Commands:\n\n/start - Start the bot\n/ban, /b, /Kick, /ban_user - Ban a user, with an optional reason\n\
         /echo - Repeat the text\n/mute - Mute a user for some minutes\n/set_age - Set your age\n\
         /roll - Roll dice, like 2d6\n/help - Show help\n/version - In the help text, out of the menu\n\
         /status - Check the bot"
    );
    // `hide` leaves the help text out, `hide_menu` stays in it, and `hide_aliases` drops the alias list.
    assert!(!help.contains("/debug_diag") && help.contains("/version") && !help.contains(", /r"));
    assert_eq!(Bang::descriptions().to_string(), "!go");
    assert!(Bang::bot_commands().is_empty());
}

#[test]
fn rename_rules_name_commands() {
    assert_eq!(LowerRule::descriptions().to_string(), "/setage");
    assert_eq!(LowerRule::parse("/setage", None).unwrap(), LowerRule::SetAge);
    assert!(matches!(LowerRule::parse("/set_age", None), Err(CommandParseError::UnknownCommand(_))));

    assert_eq!(UpperRule::descriptions().to_string(), "/SETAGE");
    assert_eq!(UpperRule::parse("/setage", None).unwrap(), UpperRule::SetAge);

    assert_eq!(PascalRule::descriptions().to_string(), "/SetAge");
    assert_eq!(PascalRule::parse("/SetAge", None).unwrap(), PascalRule::SetAge);
    assert!(matches!(PascalRule::parse("/set_age", None), Err(CommandParseError::UnknownCommand(_))));

    assert_eq!(CamelRule::descriptions().to_string(), "/setAge\n/httpStatus");
    assert_eq!(CamelRule::parse("/httpStatus", None).unwrap(), CamelRule::HttpStatus);
    assert!(matches!(CamelRule::parse("/http_status", None), Err(CommandParseError::UnknownCommand(_))));

    assert_eq!(ScreamingRule::descriptions().to_string(), "/SET_AGE");
    assert_eq!(ScreamingRule::parse("/set_age", None).unwrap(), ScreamingRule::SetAge);
    assert!(matches!(ScreamingRule::parse("/setage", None), Err(CommandParseError::UnknownCommand(_))));

    assert_eq!(IdentityRule::descriptions().to_string(), "/SetAge");
    assert_eq!(IdentityRule::parse("/SetAge", None).unwrap(), IdentityRule::SetAge);
    assert!(matches!(IdentityRule::parse("/set_age", None), Err(CommandParseError::UnknownCommand(_))));

    // A raw identifier names its command and its field without the `r#`.
    assert_eq!(RawIdent::descriptions().to_string(), "/type\n/Go");
    assert_eq!(RawIdent::parse("/type", None).unwrap(), RawIdent::r#type);
    assert_eq!(RawIdent::parse("/Go 3", None).unwrap(), RawIdent::Go { r#type: 3 });
    assert_eq!(RawIdent::parse("/Go x", None).unwrap_err().to_string(), "invalid type: invalid digit found in string");
}

#[test]
fn the_argument_helpers_agree_on_bounds() {
    assert_eq!(split_args("  a\tb  ", 1, 2).unwrap(), ["a", "b"]);
    assert_eq!(split_args("", 0, 0).unwrap(), Vec::<&str>::new());
    assert!(matches!(split_args("", 1, 2), Err(CommandParseError::TooFewArguments { expected: 1, found: 0 })));
    assert!(matches!(split_args("a b c", 0, 2), Err(CommandParseError::TooManyArguments { expected: 2, found: 3 })));

    assert_eq!(split_args_rest("42  spam  bot ", 1, true).unwrap(), (vec!["42"], "spam  bot"));
    assert_eq!(split_args_rest("  7  x", 1, false).unwrap(), (vec!["7"], "x"));
    assert_eq!(split_args_rest("", 0, false).unwrap(), (vec![], ""));
    let short = split_args_rest("42", 1, true).unwrap_err();
    assert_eq!(short.to_string(), "expected at least 2 arguments, got 1");
    assert!(matches!(short, CommandParseError::TooFewArguments { expected: 2, found: 1 }));
    let blank = split_args_rest("42  ", 1, true).unwrap_err();
    assert_eq!(blank.to_string(), "expected at least 2 arguments, got 1");
    assert!(matches!(blank, CommandParseError::TooFewArguments { expected: 2, found: 1 }));
    let tail = split_args_rest("", 0, true).unwrap_err();
    assert_eq!(tail.to_string(), "expected at least 1 argument, got 0");
    assert!(matches!(tail, CommandParseError::TooFewArguments { expected: 1, found: 0 }));

    assert_eq!(parse_rest::<String>("  hi  there ", "text").unwrap(), "hi  there");
    assert!(matches!(
        parse_rest::<String>(" \n\t ", "text"),
        Err(CommandParseError::TooFewArguments { expected: 1, found: 0 })
    ));
    assert_eq!(parse_opt_rest::<String>("  ", "text").unwrap(), None);
    assert_eq!(parse_opt_rest::<u8>(" 7 ", "age").unwrap(), Some(7));

    let err = parse_arg::<u8>("256", 2, "age").unwrap_err();
    assert_eq!(err.to_string(), "invalid age: number too large to fit in target type");
    assert!(err.source().is_some());
    assert!(matches!(err, CommandParseError::InvalidArgument { index: 2, field: "age", .. }));
    assert_eq!(parse_opt_arg::<i64>(None, 0, "user_id").unwrap(), None);
    assert!(matches!(
        parse_opt_arg::<i64>(Some("x"), 1, "user_id"),
        Err(CommandParseError::InvalidArgument { index: 1, field: "user_id", .. })
    ));
}

/// Messages built the way Telegram sends them, for what the test kit's `TestMessage` has no field for.
#[cfg(feature = "unstable-raw")]
mod raw {
    use vaegram::raw::{base, types};
    use vaegram::test::TestUpdate;

    const DATE: i32 = 1_700_000_000;
    const USER: i64 = 42;

    fn peer() -> base::Peer {
        base::Peer::PeerUser(types::PeerUser { user_id: USER })
    }

    /// The user the messages come from, so replies have somewhere to go.
    fn user() -> base::User {
        let user = types::User { access_hash: Some(1), ..types::User::new(USER) };
        base::User::User(Box::new(user))
    }

    /// A photo message whose file isn't known: enough for the text to be a caption.
    pub(super) fn photo() -> base::MessageMedia {
        let media =
            types::MessageMediaPhoto { spoiler: false, live_photo: false, photo: None, ttl_seconds: None, video: None };
        base::MessageMedia::MessageMediaPhoto(Box::new(media))
    }

    pub(super) fn bot_command(offset: i32, length: i32) -> base::MessageEntity {
        base::MessageEntity::MessageEntityBotCommand(types::MessageEntityBotCommand { offset, length })
    }

    /// A private message from `USER` carrying `text`, `media` when given, and `entities` as Telegram attaches them.
    pub(super) fn message(
        id: i32,
        text: &str,
        media: Option<base::MessageMedia>,
        entities: Vec<base::MessageEntity>,
    ) -> TestUpdate {
        let mut message = types::Message::new(id, peer(), DATE, text.to_owned());
        message.from_id = Some(peer());
        message.media = media;
        message.entities = Some(entities).filter(|entities| !entities.is_empty());
        let update =
            types::UpdateNewMessage { message: base::Message::Message(Box::new(message)), pts: id, pts_count: 1 };
        TestUpdate::Raw(base::Updates::Updates(Box::new(types::Updates {
            updates: vec![base::Update::UpdateNewMessage(Box::new(update))],
            users: vec![user()],
            chats: Vec::new(),
            date: DATE,
            seq: 0,
        })))
    }
}

#[cfg(feature = "unstable-raw")]
#[tokio::test]
async fn a_command_in_a_caption_matches_and_parses() {
    let (client, recorder) = TestBuilder::new().bot(7, Some(ME)).recording();
    client.on_message(Cmd::filter(), |msg| async move {
        let answer = match msg.parse_command::<Cmd>() {
            Ok(cmd) => format!("{cmd:?}"),
            Err(err) => format!("error: {err}"),
        };
        msg.reply(format!("{answer} text={:?} caption={:?}", msg.text(), msg.caption())).await
    });

    soon(recorder.feed(raw::message(1, "/start ref_1", Some(raw::photo()), Vec::new()))).await;
    assert_eq!(recorder.sent_texts(42), ["Start(Some(\"ref_1\")) text=\"\" caption=Some(\"/start ref_1\")"]);
}

#[cfg(feature = "unstable-raw")]
#[tokio::test]
async fn a_bot_command_entity_disagreeing_with_the_text_is_ignored() {
    use std::sync::{Arc, Mutex};

    use vaegram::enums::MessageEntityType;

    let (client, recorder) = TestBuilder::new().bot(7, Some(ME)).recording();
    client.on_message(
        Cmd::filter(),
        |msg| async move { msg.reply(format!("cmd {:?}", msg.parse_command::<Cmd>())).await },
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    client
        .on_message(filters::all(), move |msg| {
            let log = log.clone();
            async move {
                let kinds: Vec<MessageEntityType> =
                    msg.entities().map(|entities| entities.iter().map(|e| e.kind).collect()).unwrap_or_default();
                log.lock().unwrap().push(format!("command={:?} kinds={:?}", msg.command().map(|c| c.name), kinds));
                Ok(())
            }
        })
        .group(1);

    // The text starts the command, and the entity covers less of it than the whole name.
    soon(recorder.feed(raw::message(1, "/start ref", None, vec![raw::bot_command(0, 3)]))).await;
    // The entity claims a command the text doesn't start with.
    soon(recorder.feed(raw::message(2, "hello", None, vec![raw::bot_command(0, 5)]))).await;

    assert_eq!(recorder.sent_texts(42), ["cmd Ok(Start(Some(\"ref\")))"]);
    assert_eq!(
        *seen.lock().unwrap(),
        ["command=Some(\"start\") kinds=[BotCommand]", "command=None kinds=[BotCommand]"]
    );
}
