//! Offline hunts for bugs in the parser and the `Text` builder, through the public API only.
//!
//! Entity offsets are UTF-16 code units, so every case here lands on or across a surrogate pair at least once.

use vaegram::enums::{MessageEntityType, ParseMode};
use vaegram::escape_markdown;
use vaegram::test::TestBuilder;
use vaegram::types::{MessageEntity, Text};

/// The entities a `Text` reports, as `kind offset length`, in a fixed order so tests never compare order.
fn spans(text: &Text) -> Vec<(MessageEntityType, i32, i32)> {
    let mut out: Vec<_> = text.entities().iter().map(|e| (e.kind, e.offset, e.length)).collect();
    out.sort_by_key(|&(kind, offset, length)| (offset, length, format!("{kind:?}")));
    out
}

/// Everything an entity carries, sorted: what a round trip must keep for the text to read back the same.
fn describe(text: &Text) -> Vec<String> {
    let mut out: Vec<String> = text.entities().iter().map(describe_one).collect();
    out.sort();
    out
}

fn describe_one(e: &MessageEntity) -> String {
    let (url, language) = (e.url.as_deref(), e.language.as_deref());
    format!("{:?} {} {} {url:?} {language:?} {:?} {:?}", e.kind, e.offset, e.length, e.custom_emoji_id, e.unix_time)
}

#[test]
fn utf16_offsets_cover_zwj_sequences_flags_and_astral_characters() {
    // A family emoji is 3 astral characters and 2 joiners (8 units); a flag is 2 regional indicators (4 units).
    let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
    let flag = "\u{1F1FA}\u{1F1E6}";
    let text = Text::from_html(&format!("<b>{family}</b>{flag}<i>𝕏</i>"));
    let expected = format!("{family}{flag}𝕏");
    assert_eq!(text.as_str(), expected.as_str());
    assert_eq!(text.len(), 14, "8 + 4 + 2 UTF-16 units");
    assert_eq!(spans(&text), vec![(MessageEntityType::Bold, 0, 8), (MessageEntityType::Italic, 12, 2)]);
}

#[test]
fn slicing_an_offset_inside_a_surrogate_pair_moves_to_the_pair_start() {
    let text = Text::new().plain("😀").bold("b"); // "😀b": the pair is units 0..2, the b is unit 2.
    assert_eq!(text.slice(1..3).as_str(), "😀b", "a start inside the pair moves back to it");
    assert_eq!(text.slice(..1).as_str(), "", "an end inside the pair moves back too");
    assert_eq!(spans(&text.slice(2..)), vec![(MessageEntityType::Bold, 0, 1)]);
}

#[test]
fn html_numeric_entities_decode_and_count_utf16_units() {
    // Each astral numeric entity is two UTF-16 units, so the bold that follows starts at unit 4.
    let text = Text::from_html("&#128512;&#x1F1FA;<b>x</b>");
    assert_eq!(text.as_str(), "😀🇺x");
    assert_eq!(spans(&text), vec![(MessageEntityType::Bold, 4, 1)]);
    // Uppercase X, a leading zero and a lowercase hex digit all decode; a surrogate stays text.
    assert_eq!(Text::from_html("&#X41;&#065;&#x1f600;").as_str(), "AA😀");
    assert_eq!(Text::from_html("&#xD800;&#;").as_str(), "&#xD800;&#;");
}

#[test]
fn html_href_values_decode_entities_and_every_quote_style() {
    let text = Text::from_html(
        "<a href=\"https://x.y/?a=1&amp;b=&quot;2&quot;\">l</a> <a href='tg://user?id=42'>m</a> <a href=u>n</a>",
    );
    assert_eq!(text.as_str(), "l m n");
    let entities = text.entities();
    assert_eq!(entities[0].kind, MessageEntityType::TextLink);
    assert_eq!(entities[0].url.as_deref(), Some("https://x.y/?a=1&b=\"2\""));
    assert_eq!(entities[1].kind, MessageEntityType::TextMention);
    assert_eq!(entities[1].user.as_ref().map(|u| u.id), Some(42));
    assert_eq!(entities[2].url.as_deref(), Some("u"));
}

#[test]
fn html_pre_takes_its_language_from_the_code_class_or_the_pre_attribute() {
    let a = Text::from_html("<pre><code class=\"language-rust\">fn x()</code></pre>");
    assert_eq!(a.as_str(), "fn x()");
    assert_eq!(a.entities()[0].language.as_deref(), Some("rust"));
    let html = a.to_html();
    assert!(html.contains("<pre><code class=\"language-rust\">"), "{html}");

    let b = Text::from_html("<pre language=\"go\">x</pre>");
    assert_eq!(b.entities()[0].language.as_deref(), Some("go"));
    // The inner code tag's class wins over the pre's attribute.
    let c = Text::from_html("<pre language=\"go\"><code class=\"language-rust\">x</code></pre>");
    assert_eq!(c.entities()[0].language.as_deref(), Some("rust"));
}

#[test]
fn html_blockquote_spoiler_and_custom_emoji_round_trip() {
    let html = "<blockquote expandable>q</blockquote><tg-spoiler>s</tg-spoiler>\
                <tg-emoji emoji-id=\"5\">👍</tg-emoji>";
    let text = Text::from_html(html);
    assert_eq!(text.as_str(), "qs👍");
    let want = vec![
        (MessageEntityType::ExpandableBlockquote, 0, 1),
        (MessageEntityType::Spoiler, 1, 1),
        (MessageEntityType::CustomEmoji, 2, 2),
    ];
    assert_eq!(spans(&text), want);
    let round = Text::from_html(&text.to_html());
    assert_eq!(round.as_str(), text.as_str());
    assert_eq!(spans(&round), want);
}

#[test]
fn markdown_escaping_reads_back_as_text_in_both_markdown_modes() {
    let special = "\\*_-~|`[]><!()#+=.{}&";
    for mode in [ParseMode::Markdown, ParseMode::Default] {
        let parsed = Text::parse(&escape_markdown(special), mode);
        assert_eq!(parsed.as_str(), special, "{mode:?}");
        assert!(parsed.entities().is_empty(), "{mode:?} found markup in escaped text");
    }
    // `![` would start a custom emoji or a date, so the `[` must be escaped.
    let emojiish = "![x](tg://emoji?id=1)";
    let parsed = Text::from_markdown(&escape_markdown(emojiish));
    assert_eq!((parsed.as_str(), parsed.entities().len()), (emojiish, 0));
    assert_eq!(escape_markdown("**> q"), r"\*\*\> q");
}

#[test]
fn html_round_trip_preserves_text_and_entities() {
    let inputs = [
        "<b>a<i>b</i></b> c",
        "<b>ab <i>cd</b> ef</i>",
        "😀<u>é😀</u><s>s</s><tg-spoiler>p</tg-spoiler>",
        "<a href=\"https://a.b/?x=1&amp;y=&quot;2&quot;\">l</a>",
        "<tg-time unix=\"1647531900\" format=\"wDT\">t</tg-time>",
        "<pre><code class=\"language-x&amp;y\">a &lt; b</code></pre>",
        "1 &lt; 2 &amp;&amp; 3 &gt; 2",
    ];
    for input in inputs {
        let text = Text::from_html(input);
        let html = text.to_html();
        let round = Text::from_html(&html);
        assert_eq!(round.as_str(), text.as_str(), "{input:?} became {html:?}");
        assert_eq!(describe(&round), describe(&text), "{input:?} became {html:?}");
    }
}

#[test]
fn markdown_round_trip_preserves_text_and_entities() {
    let inputs = [
        "**b** __i__ --u-- ~~s~~ ||p||",
        "**ab __cd** ef__",
        "😀 **😀** [😀](https://x.y)",
        "```rust\nfn x() {}\n```",
        "[me](tg://user?id=7)",
        "> one\n> two\nafter",
        "**> q\n> r||",
        "![👍](tg://emoji?id=5368)",
        "![t](tg://time?unix=5&format=wDT)",
        "**a**\n> \\> b\n\n**c**",
    ];
    for input in inputs {
        let text = Text::from_markdown(input);
        assert!(!text.entities().is_empty(), "{input:?} lost its formatting");
        let markdown = text.to_markdown();
        let round = Text::from_markdown(&markdown);
        assert_eq!(round.as_str(), text.as_str(), "{input:?} became {markdown:?}");
        assert_eq!(describe(&round), describe(&text), "{input:?} became {markdown:?}");
    }
}

#[test]
fn plain_text_is_escaped_when_written_as_html() {
    let text = Text::new().plain("1 < 2 & \"x\" > 0");
    assert_eq!(text.to_html(), "1 &lt; 2 &amp; \"x\" &gt; 0");
    // A string that was never parsed is escaped, not read as tags.
    assert_eq!(Text::from("<b>x</b>").to_html(), "&lt;b&gt;x&lt;/b&gt;");
    assert_eq!(Text::from_html("<b>x</b>").to_html(), "<b>x</b>");
}

#[test]
fn built_text_reports_utf16_entities() {
    let text = Text::new()
        .plain("😀 ")
        .bold("é😀")
        .mention("m", 42)
        .custom_emoji("👍", 5368)
        .date_time("t", 9, "wDT")
        .link("l", "https://a.b");
    assert_eq!(text.as_str(), "😀 é😀m👍tl");
    let entities: Vec<MessageEntity> = text.entities();
    let find = |k: MessageEntityType| entities.iter().find(|e| e.kind == k).cloned();
    let bold = find(MessageEntityType::Bold).expect("bold");
    assert_eq!((bold.offset, bold.length), (3, 3), "😀 and é are 3 units before the bold");
    let emoji = find(MessageEntityType::CustomEmoji).expect("custom emoji");
    assert_eq!(emoji.custom_emoji_id, Some(5368));
    let mention = find(MessageEntityType::TextMention).expect("mention");
    assert_eq!(mention.user.as_ref().map(|u| u.id), Some(42));
    let date = find(MessageEntityType::DateTime).expect("date");
    assert_eq!((date.unix_time, date.offset, date.length), (Some(9), 9, 1));
    let link = find(MessageEntityType::TextLink).expect("link");
    assert_eq!((link.url.as_deref(), link.offset), (Some("https://a.b"), 10));
}

#[test]
fn default_mode_reads_markdown_and_html_and_escapes_both() {
    let text = Text::parse("**b** <i>i</i> &amp; [c](https://x.y)", ParseMode::Default);
    assert_eq!(text.as_str(), "b i & c");
    assert_eq!(
        spans(&text),
        vec![(MessageEntityType::Bold, 0, 1), (MessageEntityType::Italic, 2, 1), (MessageEntityType::TextLink, 6, 1),]
    );
    // The mixed mode reads HTML too, so a literal tag needs the escaping `escape_markdown` gives it.
    let literal = "<b>&</b> **x**";
    let escaped = Text::parse(&escape_markdown(literal), ParseMode::Default);
    assert_eq!((escaped.as_str(), escaped.entities().len()), (literal, 0));
}

#[tokio::test]
async fn send_message_reads_the_request_parse_mode_before_the_client_default() {
    let (client, recorder) = TestBuilder::new().parse_mode(ParseMode::Html).recording();
    client.send_message(42, "<b>a</b>").await.unwrap(); // no request mode: the client's HTML applies
    client.send_message(42, "**b**").markdown().await.unwrap(); // the request overrides it
    client.send_message(42, "<b>c</b>").parse_mode(ParseMode::Disabled).await.unwrap();
    client.send_message(42, "<b>d</b>").markdown().await.unwrap(); // Markdown leaves tags as text
    assert_eq!(recorder.sent_texts(42), ["a", "b", "<b>c</b>", "<b>d</b>"]);
}

#[tokio::test]
async fn a_built_text_is_sent_as_is_whatever_the_parse_mode() {
    let (client, recorder) = TestBuilder::new().parse_mode(ParseMode::Html).recording();
    // `plain` marks the text as built, so the client's HTML mode must not read its markup.
    let built = Text::new().plain("<b>x</b>").bold("y");
    client.send_message(42, built).await.unwrap();
    assert_eq!(recorder.sent_texts(42), ["<b>x</b>y"]);
}

#[tokio::test]
async fn a_sent_text_is_trimmed_and_its_entities_stay_inside() {
    let (client, recorder) = TestBuilder::new().parse_mode(ParseMode::Html).recording();
    // The trailing newline of a pre block is dropped, so its entity must not run past the trimmed text.
    client.send_message(42, "  <pre>out\n</pre>  ").await.unwrap();
    assert_eq!(recorder.sent_texts(42), ["out"]);
    // Whitespace inside the first entity is kept: it is the block's own indentation.
    client.send_message(42, "  <pre> a</pre>  ").await.unwrap();
    assert_eq!(recorder.sent_texts(42), ["out", " a"]);
}
