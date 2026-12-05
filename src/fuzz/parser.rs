//! The HTML and Markdown entity parsers: random markup up to the message limit, the shapes that make them scan or
//! nest far, and the escaping helpers read back as the text they escaped.

use crate::enums::ParseMode;
use crate::parser::{MAX_NESTING, escape_html, escape_markdown, parse, unparse};

use super::{Rng, fuzz_loop};

const MODES: [ParseMode; 4] = [ParseMode::Disabled, ParseMode::Html, ParseMode::Markdown, ParseMode::Default];

/// Every character either parser reads as markup, next to letters, digits, an astral character, a zero-width joiner
/// and a bidi override.
const PALETTE: &[char] = &[
    '<', '>', '&', '"', '\'', '*', '_', '~', '`', '[', ']', '(', ')', '|', '!', '\\', '#', '-', '\n', ' ', 'a', 'Z',
    '0', '9', 'é', '漢', '🙂', '\u{200d}', '\u{202e}',
];

/// A hundred thousand `<b>` tags with a character between them, so every span the parser keeps is non-empty.
fn nested_bold() -> String {
    let mut text = "<b>x".repeat(100_000);
    text.push_str(&"</b>".repeat(100_000));
    text
}

/// Shapes that make a parser keep state past its nesting limit or scan far for a closing mark.
fn hostile() -> Vec<String> {
    vec![
        nested_bold(),
        "<b>".repeat(100_000),
        "**".repeat(100_000),
        "<b><i><u><s><tg-spoiler><code><pre><a href=\"tg://user?id=1\">".into(),
        "&amp;&#x1F600;&#999999999;&".into(),
        format!("<{}>", "a".repeat(64 << 10)),
        format!("<a href=\"{}\">", "&".repeat(64 << 10)),
    ]
}

fn random(rng: &mut Rng, len: usize) -> String {
    (0..len).map(|_| PALETTE[rng.below(PALETTE.len())]).collect()
}

/// Parses `input` in every mode and renders it back; a panic anywhere fails the test.
fn round_trip(input: &str) {
    for mode in MODES {
        unparse(&parse(input, mode), mode);
    }
}

#[test]
fn parser_never_panics() {
    for input in hostile() {
        round_trip(&input);
    }
    // Tags past the limit are counted, not stacked, so the hundred thousand openings come back as MAX_NESTING spans.
    assert_eq!(parse(&nested_bold(), ParseMode::Html).entities().len(), MAX_NESTING);

    fuzz_loop("parser/text", 0x6a09_e667_f3bc_c908, 2_000, |rng, _| {
        let len = rng.below(4097);
        let input = random(rng, len);
        round_trip(&input);
        // Escaped text reads back as itself: the helpers escape every character a parser reads as markup.
        assert_eq!(parse(&escape_html(&input), ParseMode::Html).as_str(), input.as_str(), "{input:?}");
        assert_eq!(parse(&escape_markdown(&input), ParseMode::Markdown).as_str(), input.as_str(), "{input:?}");
    });
}
