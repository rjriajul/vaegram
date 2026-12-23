use std::str::SplitWhitespace;

/// Longest command name, in characters.
const MAX_NAME: usize = 32;

/// A command read from message text, borrowed from it.
///
/// `/ban@MyBot 42 spam` has the name `ban`, the bot `MyBot` and the arguments `42 spam`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct Command<'a> {
    /// Command name without the prefix and without the `@bot` suffix, in the case it was typed in. The command
    /// filters match it without case (`command_case_sensitive` aside), so compare it without case too when it
    /// must agree with them.
    pub name: &'a str,
    /// Bot named after `@`. `None` if the command carries no mention.
    pub bot: Option<&'a str>,
    rest: &'a str,
}

impl<'a> Command<'a> {
    pub(crate) fn parse(text: &'a str, prefixes: &str) -> Option<Command<'a>> {
        Command::read(Command::body(text, prefixes)?)
    }

    pub(crate) fn parse_prefixed<S: AsRef<str>>(text: &'a str, prefixes: &[S]) -> Option<Command<'a>> {
        Command::read(Command::body_prefixed(text, prefixes)?)
    }

    /// `text` after its first character, when that is one of `prefixes`.
    pub(crate) fn body(text: &'a str, prefixes: &str) -> Option<&'a str> {
        let mut chars = text.chars();
        let first = chars.next()?;
        prefixes.chars().any(|prefix| prefix == first).then_some(chars.as_str())
    }

    /// `text` after the longest of `prefixes` that starts it; empty prefixes never match.
    pub(crate) fn body_prefixed<S: AsRef<str>>(text: &'a str, prefixes: &[S]) -> Option<&'a str> {
        let starts = prefixes.iter().map(AsRef::as_ref).filter(|p| !p.is_empty() && text.starts_with(p));
        starts.map(str::len).max().map(|len| &text[len..])
    }

    /// Reads the command whose prefix was taken off `body`. A name is 1 to 32 letters, digits or underscores, so
    /// `/usr/bin/python3:` or `/start:` is no command.
    pub(crate) fn read(body: &'a str) -> Option<Command<'a>> {
        let (first, rest) = body.split_once(char::is_whitespace).unwrap_or((body, ""));
        let (name, bot) = match first.split_once('@') {
            Some((name, bot)) => (name, Some(bot)),
            None => (first, None),
        };
        let valid = (1..=MAX_NAME).contains(&name.chars().take(MAX_NAME + 1).count())
            && name.chars().all(|c| c.is_alphanumeric() || c == '_');
        valid.then_some(Command { name, bot, rest: rest.trim_start() })
    }

    pub(crate) fn is_for(&self, me: Option<&str>) -> bool {
        self.bot.is_none_or(|bot| me.is_some_and(|me| me.eq_ignore_ascii_case(bot)))
    }

    /// Iterates over the whitespace-separated arguments after the command.
    pub fn args(&self) -> SplitWhitespace<'a> {
        self.rest.split_whitespace()
    }

    /// Returns the zero-based `i`-th argument. `None` if there are fewer.
    pub fn arg(&self, i: usize) -> Option<&'a str> {
        self.args().nth(i)
    }

    /// Returns everything after the command, with leading whitespace removed.
    pub fn rest(&self) -> &'a str {
        self.rest
    }
}

#[cfg(test)]
mod tests {
    use super::Command;

    fn read<'a>(text: &'a str, me: Option<&str>) -> Option<(&'a str, Vec<&'a str>)> {
        let c = Command::parse(text, "/").filter(|c| c.is_for(me))?;
        Some((c.name, c.args().collect()))
    }

    #[test]
    fn parses_commands() {
        assert_eq!(read("/start", None), Some(("start", vec![])));
        assert_eq!(read("/echo  hi there", None), Some(("echo", vec!["hi", "there"])));
        assert_eq!(read("/start@MyBot x", Some("mybot")), Some(("start", vec!["x"])));
        assert_eq!(read("/start@OtherBot", Some("mybot")), None);
        assert_eq!(read("/start@MyBot", None), None);
        assert_eq!(read("start", None), None);
        assert_eq!(read("/", None), None);
        assert_eq!(read("/ start", None), None);
        assert_eq!(read("", None), None);
    }

    #[test]
    fn keeps_the_rest_and_custom_prefixes() {
        let c = Command::parse("!ban  42 spam  ", "!.").unwrap();
        assert_eq!((c.name, c.bot, c.rest(), c.arg(1), c.arg(2)), ("ban", None, "42 spam  ", Some("spam"), None));
        assert_eq!(Command::parse(".ban", "!.").map(|c| c.name), Some("ban"));
        assert_eq!(Command::parse("/ban", "!."), None);
    }

    #[test]
    fn string_prefixes_take_the_longest_match() {
        let c = Command::parse_prefixed("!xban@MyBot 42", &["!", "!x"]).unwrap();
        assert_eq!((c.name, c.bot, c.rest()), ("ban", Some("MyBot"), "42"));
        assert_eq!(Command::parse_prefixed("!ban", &["!", "!x"]).map(|c| c.name), Some("ban"));
        assert_eq!(Command::parse_prefixed("..go", &[".", ".."]).map(|c| c.name), Some("go"));
        assert_eq!(Command::parse_prefixed("/go", &[".", "!x"]), None);
        assert_eq!(Command::parse_prefixed("!x", &["!x"]), None);
        assert_eq!(Command::parse_prefixed("!x go", &["!x"]), None);
        assert_eq!(Command::parse_prefixed("go", &[""]), None);
        assert_eq!(Command::parse_prefixed("пуск", &["пу"]).map(|c| c.name), Some("ск"));
    }

    #[test]
    fn commands_check_the_bot_name_and_split_on_whitespace() {
        assert_eq!(read("/start@mybot", Some("MyBot")), Some(("start", vec![])));
        assert_eq!(read("/start@", Some("mybot")), None);
        assert_eq!(read("/@mybot", Some("mybot")), None);
        assert_eq!(read("/start@mybot@x", Some("mybot")), None);
        assert_eq!(read("/start@mybotx", Some("mybot")), None);
        assert_eq!(read(" /start", None), None);
        assert_eq!(read("/go\tfast\nnow ", None), Some(("go", vec!["fast", "now"])));
        assert_eq!(read("/go@mybot\nx", Some("mybot")), Some(("go", vec!["x"])));
        assert_eq!(read("/пуск арг", None), Some(("пуск", vec!["арг"])));
        assert_eq!(Command::parse("пуск", "п").map(|c| c.name), Some("уск"));
    }

    #[test]
    fn a_name_is_one_to_32_letters_digits_or_underscores() {
        assert_eq!(read("/usr/bin/python3:", None), None);
        assert_eq!(read("/start:", None), None);
        assert_eq!(read("/a-b", None), None);
        assert_eq!(read("/start.", None), None);
        assert_eq!(read("/Do_It2 x", None), Some(("Do_It2", vec!["x"])));
        let longest = "a".repeat(32);
        assert_eq!(read(&format!("/{longest} x"), None), Some((longest.as_str(), vec!["x"])));
        assert_eq!(read(&format!("/{longest}a"), None), None);
    }
}
