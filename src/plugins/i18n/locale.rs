//! A locale: its file's format, and its language's plural rule.

use std::collections::HashMap;
use std::sync::Arc;

/// The texts of each key, by [`Form`].
pub(super) type Texts = HashMap<String, [Option<String>; 4]>;

#[derive(Clone)]
pub(super) struct Locale {
    pub(super) code: Arc<str>,
    rule: fn(u64) -> Form,
    pub(super) texts: Texts,
}

impl Locale {
    pub(super) fn new(code: &str, texts: Texts) -> Self {
        Locale { code: code.into(), rule: rule(code), texts }
    }

    /// The text under `key`, in the form for `count`.
    pub(super) fn text(&self, key: &str, count: Option<i64>) -> Option<&str> {
        let forms = self.texts.get(key)?;
        let form = count.map_or(Form::Other, |count| (self.rule)(count.unsigned_abs()));
        forms[form as usize].as_deref().or(forms[Form::Other as usize].as_deref())
    }
}

/// Whether two language codes are the same, in any case and with `-` or `_`.
pub(super) fn same_code(a: &str, b: &str) -> bool {
    let plain = |c: u8| if c == b'_' { b'-' } else { c.to_ascii_lowercase() };
    a.bytes().map(plain).eq(b.bytes().map(plain))
}

/// A plural category of CLDR.
#[derive(Clone, Copy)]
enum Form {
    One,
    Few,
    Many,
    Other,
}

/// CLDR's cardinal rule of a language, for whole numbers.
fn rule(code: &str) -> fn(u64) -> Form {
    use Form::{Few, Many, One, Other};

    let code = code.to_ascii_lowercase().replace('_', "-");
    match code.split('-').next().unwrap_or_default() {
        "af" | "az" | "bg" | "da" | "de" | "el" | "en" | "eo" | "et" | "eu" | "fi" | "gl" | "hu" | "ka" | "kk"
        | "ku" | "ky" | "ml" | "mn" | "mr" | "nb" | "ne" | "nl" | "nn" | "no" | "or" | "ps" | "sd" | "so" | "sq"
        | "sv" | "sw" | "ta" | "te" | "tk" | "tr" | "ug" | "ur" | "uz" => |n: u64| if n == 1 { One } else { Other },
        "am" | "as" | "bn" | "fa" | "gu" | "hi" | "hy" | "kn" | "pa" | "si" | "zu" => {
            |n: u64| if n <= 1 { One } else { Other }
        }
        "is" | "mk" => |n: u64| if n % 10 == 1 && n % 100 != 11 { One } else { Other },
        // Portugal's zero is plural, Brazil's isn't.
        "pt" if code == "pt-pt" => |n: u64| if n == 1 { One } else { millions(n) },
        "ca" | "es" | "it" => |n: u64| if n == 1 { One } else { millions(n) },
        "fr" | "pt" => |n: u64| if n <= 1 { One } else { millions(n) },
        "cs" | "sk" => |n: u64| match n {
            1 => One,
            2..=4 => Few,
            _ => Other,
        },
        "ro" => |n: u64| match (n, n % 100) {
            (1, _) => One,
            (0, _) | (_, 1..=19) => Few,
            _ => Other,
        },
        "lt" => |n: u64| match (n % 10, n % 100) {
            (0, _) | (_, 11..=19) => Other,
            (1, _) => One,
            _ => Few,
        },
        "bs" | "hr" | "sr" => |n: u64| slavic(n, Other),
        "be" | "ru" | "uk" => |n: u64| slavic(n, Many),
        "pl" => |n: u64| match slavic(n, Many) {
            One if n != 1 => Many,
            form => form,
        },
        _ => |_| Other,
    }
}

fn millions(n: u64) -> Form {
    if n != 0 && n % 1_000_000 == 0 { Form::Many } else { Form::Other }
}

fn slavic(n: u64, rest: Form) -> Form {
    match (n % 10, n % 100) {
        (_, 11..=14) => rest,
        (1, _) => Form::One,
        (2..=4, _) => Form::Few,
        _ => rest,
    }
}

/// A `key = text` of a file, and the line it starts on.
struct Entry<'a> {
    line: usize,
    key: &'a str,
    form: Form,
    text: String,
}

/// Reads a locale's file. An error is the line's number and what is wrong with it.
pub(super) fn read(file: &str) -> Result<Texts, (usize, &'static str)> {
    let mut entries: Vec<Entry<'_>> = Vec::new();
    // Blank lines since the last text, which belong to it when an indented line follows.
    let mut blank = 0;
    // Some editors start a file with a byte order mark.
    for (number, line) in (1..).zip(file.trim_start_matches('\u{feff}').lines()) {
        let line = line.trim_end();
        if line.is_empty() {
            blank += 1;
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        let text = if line.starts_with([' ', '\t']) {
            let above =
                entries.last_mut().ok_or((number, "an indented line continues a text, and none is above it"))?;
            if !above.text.is_empty() {
                above.text.extend(std::iter::repeat_n('\n', blank + 1));
            }
            above.text.push_str(line.trim_start());
            line
        } else {
            let (key, text) =
                line.split_once('=').ok_or((number, "expected `key = text`; indent a line that continues a text"))?;
            let (key, form) = read_key(key).map_err(|why| (number, why))?;
            entries.push(Entry { line: number, key, form, text: text.trim_start().to_owned() });
            text
        };
        blank = 0;
        if pieces(text).any(|piece| matches!(piece, Piece::Stray(_))) {
            return Err((
                number,
                "a placeholder is `{name}`, of letters, digits and single `_`; write `{{` and `}}` for braces",
            ));
        }
    }

    let mut texts = Texts::new();
    for entry in &mut entries {
        if entry.text.is_empty() {
            return Err((entry.line, "the key has no text"));
        }
        let forms = texts.entry(entry.key.to_owned()).or_default();
        if forms[entry.form as usize].replace(std::mem::take(&mut entry.text)).is_some() {
            return Err((entry.line, "the key is in the file already"));
        }
    }
    match entries.iter().find(|entry| texts[entry.key][Form::Other as usize].is_none()) {
        Some(entry) => Err((entry.line, "the key also needs a text for `[other]`, or one without a form")),
        None => Ok(texts),
    }
}

/// Reads what is before the `=`: a key, and a plural form if it has one.
fn read_key(head: &str) -> Result<(&str, Form), &'static str> {
    let (key, form) = match head.trim_end().split_once('[') {
        None => (head, Form::Other),
        Some((key, "one]")) => (key, Form::One),
        Some((key, "few]")) => (key, Form::Few),
        Some((key, "many]")) => (key, Form::Many),
        Some((key, "other]")) => (key, Form::Other),
        Some(_) => return Err("a plural form is `[one]`, `[few]`, `[many]` or `[other]`"),
    };
    let key = key.trim_end();
    if key.is_empty() || !key.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.')) {
        return Err("a key is letters, digits, `_`, `-` and `.`; indent a line that continues a text");
    }
    Ok((key, form))
}

pub(super) enum Piece<'a> {
    Text(&'a str),
    /// A placeholder's name.
    Name(&'a str),
    /// A brace that is neither doubled nor part of a placeholder. [`read`] lets none into a locale.
    Stray(&'a str),
}

/// Cuts a text at its braces.
pub(super) fn pieces(mut text: &str) -> impl Iterator<Item = Piece<'_>> {
    std::iter::from_fn(move || {
        if text.is_empty() {
            return None;
        }
        let (piece, rest) = first_piece(text);
        text = rest;
        Some(piece)
    })
}

/// The first piece of a text that isn't empty, and what follows it.
fn first_piece(text: &str) -> (Piece<'_>, &str) {
    let plain = text.find(['{', '}']).unwrap_or(text.len());
    if plain > 0 {
        return (Piece::Text(&text[..plain]), &text[plain..]);
    }
    let (brace, after) = text.split_at(1);
    if let Some(after) = after.strip_prefix(brace) {
        return (Piece::Text(brace), after);
    }
    match after.split_once('}') {
        Some((name, after)) if brace == "{" && is_name(name) => (Piece::Name(name), after),
        _ => (Piece::Stray(brace), after),
    }
}

/// Whether `name` can be a placeholder's: `__` is markup in Markdown.
fn is_name(name: &str) -> bool {
    !name.is_empty() && !name.contains("__") && name.chars().all(|c| c.is_alphanumeric() || c == '_')
}
