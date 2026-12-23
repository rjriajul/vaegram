use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write;

use super::{Kind, MAX_NESTING, Markup};
use crate::types::Text;

const TAGS: [&str; 19] = [
    "b",
    "strong",
    "i",
    "em",
    "u",
    "ins",
    "s",
    "strike",
    "del",
    "tg-spoiler",
    "span",
    "code",
    "pre",
    "a",
    "blockquote",
    "tg-emoji",
    "emoji",
    "spoiler",
    "tg-time",
];

struct Tag<'a> {
    name: &'a str,
    closing: bool,
    self_closing: bool,
    attrs: &'a str,
}

impl<'a> Tag<'a> {
    /// The value of the first attribute `key`, empty for one without a value.
    fn attr(&self, key: &str) -> Option<Cow<'a, str>> {
        let mut s = self.attrs;
        loop {
            s = s.trim_start();
            let key_end = s.find(|c: char| c == '=' || c.is_whitespace()).unwrap_or(s.len());
            if key_end == 0 {
                return None;
            }
            let found = s[..key_end].eq_ignore_ascii_case(key);
            s = s[key_end..].trim_start();
            let mut value = "";
            if let Some(v) = s.strip_prefix('=').map(str::trim_start) {
                (value, s) = match v.chars().next() {
                    Some(q @ ('"' | '\'')) => v[1..].split_once(q).unwrap_or((&v[1..], "")),
                    _ => v.split_at(v.find(char::is_whitespace).unwrap_or(v.len())),
                };
            }
            if found {
                return Some(decode(value));
            }
        }
    }
}

struct Open {
    /// The HTML tag or the Markdown delimiter that opened the span; no two are written the same.
    name: &'static str,
    start: i32,
    kind: Option<Kind>,
}

/// The spans being read and not yet closed, oldest first. Closing one closes and reopens every span opened after
/// it, so the entities come out nested whatever order the markup was closed in.
#[derive(Default)]
pub(super) struct Stack {
    open: Vec<Open>,
    // Tags opened past MAX_NESTING, by name. They are always the innermost ones (every tag opened while some are
    // left goes here too), so a closing tag pairs with them first and never ends an outer tag early.
    deeper: HashMap<&'static str, usize>,
    deeper_left: usize,
}

impl Stack {
    pub(super) fn has(&self, name: &str) -> bool {
        self.open.iter().any(|o| o.name == name)
    }

    /// Inside an HTML `code` or `pre`, where Markdown is plain text.
    pub(super) fn in_code(&self) -> bool {
        self.open.iter().any(|o| matches!(o.kind, Some(Kind::Code | Kind::Pre(_))))
    }

    pub(super) fn delimiter(&mut self, name: &'static str, kind: Kind, out: &Text) {
        self.open.push(Open { name, start: out.len, kind: Some(kind) });
    }

    /// Ends the innermost open `name`, if there is one.
    pub(super) fn close(&mut self, name: &str, out: &mut Text) -> bool {
        let Some(i) = self.open.iter().rposition(|o| o.name == name) else { return false };
        let Open { start, kind, .. } = self.open.remove(i);
        for inner in &mut self.open[i..] {
            if let Some(kind) = &inner.kind {
                out.span(kind.clone(), inner.start);
            }
            inner.start = out.len;
        }
        if let Some(kind) = kind {
            out.span(kind, start);
        }
        true
    }

    fn tag(&mut self, tag: &Tag, out: &mut Text) {
        // Unknown tags format nothing; kept off the stack, unclosed ones can't use up MAX_NESTING.
        let Some(&name) = TAGS.iter().find(|name| name.eq_ignore_ascii_case(tag.name)) else { return };
        // `<b/>` opens nothing: it is closed by its own `/`, so it must not leave a span open for the rest of the
        // text nor close an earlier one.
        if tag.self_closing {
            return;
        }
        if tag.closing {
            if let Some(n) = self.deeper.get_mut(name).filter(|n| **n > 0) {
                (*n, self.deeper_left) = (*n - 1, self.deeper_left - 1);
            } else {
                self.close(name, out);
            }
        } else if self.deeper_left == 0 && self.open.len() < MAX_NESTING {
            let kind = kind_of(name, tag, &mut self.open);
            self.open.push(Open { name, start: out.len, kind });
        } else {
            *self.deeper.entry(name).or_default() += 1;
            self.deeper_left += 1;
        }
    }
}

/// Every `<` of a text whose tag no `>` ends, by how many bytes the text has left there, in ascending order. Filled
/// when the first one is met: each would be scanned to the end of the text otherwise, which takes a time quadratic
/// in the text's length.
#[derive(Default)]
pub(super) struct Unclosed(Vec<usize>);

impl Unclosed {
    fn has(&self, rest: &str) -> bool {
        self.0.binary_search(&rest.len()).is_ok()
    }

    /// Finds the ones in `rest` in one pass from its end.
    fn fill(&mut self, rest: &str) {
        // Whether a `>` ends a tag when read from here on outside quotes, inside `"` and inside `'`.
        let (mut bare, mut double, mut single) = (false, false, false);
        for (i, b) in rest.bytes().enumerate().rev() {
            match b {
                b'>' => bare = true,
                b'"' => std::mem::swap(&mut bare, &mut double),
                b'\'' => std::mem::swap(&mut bare, &mut single),
                b'<' if !bare => self.0.push(rest.len() - i),
                _ => {}
            }
        }
    }
}

/// Reads the tag or entity `rest` starts with, if it has one, and returns how many bytes it took. `unclosed` belongs
/// to the text `rest` is the end of.
pub(super) fn read_markup(rest: &str, stack: &mut Stack, unclosed: &mut Unclosed, out: &mut Text) -> Option<usize> {
    match rest.as_bytes().first()? {
        b'<' => {
            let (tag, len) = read_tag(rest, unclosed)?;
            stack.tag(&tag, out);
            Some(len)
        }
        b'&' => {
            let (c, len) = read_entity(rest)?;
            out.push(c);
            Some(len)
        }
        _ => None,
    }
}

pub(super) fn parse(src: &str) -> Text {
    let mut out = Text::with_capacity(src.len());
    let (mut stack, mut unclosed) = (Stack::default(), Unclosed::default());
    let mut rest = src;
    while !rest.is_empty() {
        let plain = rest.bytes().position(|b| matches!(b, b'<' | b'&')).unwrap_or(rest.len());
        out.push_str(&rest[..plain]);
        rest = &rest[plain..];
        if let Some(len) = read_markup(rest, &mut stack, &mut unclosed, &mut out) {
            rest = &rest[len..];
        } else if let Some(c) = rest.chars().next() {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

fn kind_of(name: &str, tag: &Tag, open: &mut [Open]) -> Option<Kind> {
    Some(match name {
        "b" | "strong" => Kind::Bold,
        "i" | "em" => Kind::Italic,
        "u" | "ins" => Kind::Underline,
        "s" | "strike" | "del" => Kind::Strike,
        // `spoiler` and `emoji id=` are alternative spellings of the Bot API's tags.
        "tg-spoiler" | "spoiler" => Kind::Spoiler,
        "span" if tag.attr("class").as_deref() == Some("tg-spoiler") => Kind::Spoiler,
        "code" => {
            if let Some(Open { kind: Some(Kind::Pre(language)), .. }) = open.last_mut() {
                if let Some(lang) = tag.attr("class").as_deref().and_then(|c| c.strip_prefix("language-")) {
                    *language = lang.to_owned();
                }
                return None;
            }
            Kind::Code
        }
        "pre" => Kind::Pre(tag.attr("language").unwrap_or_default().into_owned()),
        "a" => Kind::link(tag.attr("href")?.into_owned()),
        "blockquote" => Kind::Blockquote(tag.attr("expandable").is_some()),
        "tg-emoji" => Kind::CustomEmoji(tag.attr("emoji-id")?.parse().ok()?),
        "emoji" => Kind::CustomEmoji(tag.attr("id")?.parse().ok()?),
        "tg-time" => Kind::date_time(tag.attr("unix")?.parse().ok()?, &tag.attr("format").unwrap_or_default()),
        _ => return None,
    })
}

fn read_tag<'a>(s: &'a str, unclosed: &mut Unclosed) -> Option<(Tag<'a>, usize)> {
    let closing = s[1..].starts_with('/');
    let after = &s[1 + usize::from(closing)..];
    let name_end = after.bytes().position(|b| !b.is_ascii_alphanumeric() && b != b'-').unwrap_or(after.len());
    let (name, after) = after.split_at(name_end);
    // Checked before looking for the `>`, so a `<` that starts no tag costs no scan of the text after it.
    let named = if closing { !name.is_empty() } else { name.starts_with(|c: char| c.is_ascii_alphabetic()) };
    let ends = after.starts_with(|c: char| c == '>' || c.is_whitespace()) || after.starts_with("/>");
    if !named || !ends || unclosed.has(s) {
        return None;
    }
    let mut quote = None;
    let end = after.bytes().position(|b| {
        match (quote, b) {
            (None, b'>') => return true,
            (None, b'"' | b'\'') => quote = Some(b),
            (Some(q), b) if b == q => quote = None,
            _ => {}
        }
        false
    });
    let Some(end) = end else {
        unclosed.fill(s);
        return None;
    };
    let body = &after[..end];
    let (self_closing, attrs) = match body.strip_suffix('/') {
        Some(attrs) if attrs.is_empty() || attrs.ends_with([' ', '"', '\'']) => (true, attrs),
        _ => (false, body),
    };
    Some((Tag { name, closing, self_closing, attrs }, s.len() - after.len() + end + 1))
}

fn decode(s: &str) -> Cow<'_, str> {
    if !s.contains('&') {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        let (c, len) = if c == '&' { read_entity(rest) } else { None }.unwrap_or((c, c.len_utf8()));
        out.push(c);
        rest = &rest[len..];
    }
    Cow::Owned(out)
}

fn read_entity(s: &str) -> Option<(char, usize)> {
    let end = s.bytes().take(12).position(|b| b == b';')?;
    let c = match &s[1..end] {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{a0}',
        name => {
            let n = name.strip_prefix('#')?;
            let code = match n.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => n.parse().ok()?,
            };
            char::from_u32(code)?
        }
    };
    Some((c, end + 1))
}

pub(super) fn unparse(text: &Text) -> String {
    let mut out = Html(String::with_capacity(text.text.len()));
    super::walk(&text.text, text.spans.clone(), &mut out);
    out.0
}

struct Html(String);

impl Html {
    fn attr(&mut self, value: &str) {
        for c in value.chars() {
            match c {
                '&' => self.0.push_str("&amp;"),
                '"' => self.0.push_str("&quot;"),
                c => self.0.push(c),
            }
        }
    }
}

impl Markup for Html {
    fn open(&mut self, kind: &Kind) {
        let tag = match kind {
            Kind::Bold => "<b>",
            Kind::Italic => "<i>",
            Kind::Underline => "<u>",
            Kind::Strike => "<s>",
            Kind::Spoiler => "<tg-spoiler>",
            Kind::Code => "<code>",
            Kind::Pre(language) if language.is_empty() => "<pre>",
            Kind::Pre(language) => {
                self.0.push_str("<pre><code class=\"language-");
                self.attr(language);
                "\">"
            }
            Kind::Link(url) => {
                self.0.push_str("<a href=\"");
                self.attr(url);
                "\">"
            }
            Kind::Mention(user_id) => {
                let _ = write!(self.0, "<a href=\"tg://user?id={user_id}\">");
                ""
            }
            Kind::Blockquote(false) => "<blockquote>",
            Kind::Blockquote(true) => "<blockquote expandable>",
            Kind::CustomEmoji(document_id) => {
                let _ = write!(self.0, "<tg-emoji emoji-id=\"{document_id}\">");
                ""
            }
            &Kind::DateTime(unix_time, flags) => {
                let _ = write!(self.0, "<tg-time unix=\"{unix_time}\"");
                if flags != 0 {
                    let _ = write!(self.0, " format=\"{}\"", super::date_time_format(flags));
                }
                ">"
            }
        };
        self.0.push_str(tag);
    }

    fn close(&mut self, kind: &Kind) {
        self.0.push_str(match kind {
            Kind::Bold => "</b>",
            Kind::Italic => "</i>",
            Kind::Underline => "</u>",
            Kind::Strike => "</s>",
            Kind::Spoiler => "</tg-spoiler>",
            Kind::Code => "</code>",
            Kind::Pre(language) if language.is_empty() => "</pre>",
            Kind::Pre(_) => "</code></pre>",
            Kind::Link(_) | Kind::Mention(_) => "</a>",
            Kind::Blockquote(_) => "</blockquote>",
            Kind::CustomEmoji(_) => "</tg-emoji>",
            Kind::DateTime(..) => "</tg-time>",
        });
    }

    fn char(&mut self, _: i32, c: char) {
        match c {
            '&' => self.0.push_str("&amp;"),
            '<' => self.0.push_str("&lt;"),
            '>' => self.0.push_str("&gt;"),
            c => self.0.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse;
    use crate::parser::Kind;

    #[test]
    fn a_self_closing_tag_opens_no_span() {
        // `/` closes the tag itself, so it must not open a span that a later closing tag ends, nor be the one a
        // closing tag ends instead of the open tag it belongs to.
        let cases = [
            ("<b/>x", "x", vec![]),
            ("<a href=\"https://t.me\"/>x", "x", vec![]),
            ("<tg-spoiler/>x", "x", vec![]),
            ("<br/>x", "x", vec![]),
            ("<b/>x</b>", "x", vec![]),
            ("<i><b/>x</i>", "x", vec![(Kind::Italic, 0, 1)]),
            ("<b>a<b/>c</b>", "ac", vec![(Kind::Bold, 0, 2)]),
        ];
        for (src, text, spans) in cases {
            let parsed = parse(src);
            let found: Vec<_> = parsed.spans.into_iter().map(|s| (s.kind, s.start, s.end)).collect();
            assert_eq!((parsed.text.as_str(), found), (text, spans), "{src}");
        }
    }
}
