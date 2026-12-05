//! `gen`: writes src/bot_api/raw/types.rs and src/bot_api/raw/methods.rs from tools/botapi/spec.json.
// Reads spec.json, vendored from github.com/PaulSonOfLars/telegram-bot-api-spec (MIT license).

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

const WIDTH: usize = 120;
/// Size difference (estimated bytes) between the two largest enum variants above which the largest gets boxed.
const BOX_MARGIN: i64 = 100;
/// Estimated bytes above which a struct held in another struct's field is boxed.
const LARGE_FIELD: i64 = 512;
/// Estimated bytes of the `serde_json::Value` an untagged enum keeps an unknown kind in.
const VALUE_SIZE: i64 = 80;

const SIZES: [(&str, i64); 7] = [
    ("i64", 8),
    ("f64", 8),
    ("bool", 1),
    ("String", 24),
    ("InputFile", 48),
    ("ChatId", 32),
    ("serde_json::Value", VALUE_SIZE),
];
const NICHE: [&str; 5] = ["String", "bool", "InputFile", "ChatId", "serde_json::Value"];
const KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern", "false", "fn",
    "for", "gen", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return", "static",
    "struct", "super", "trait", "true", "type", "unsafe", "use", "where", "while", "abstract", "become", "box", "do",
    "final", "macro", "override", "priv", "try", "typeof", "unsized", "virtual", "yield",
];
/// Field and return unions no abstract spec type covers, named by hand: their sorted members, name and doc.
const UNIONS: &[(&[&str], &str, &str)] = &[
    (
        &["ForceReply", "InlineKeyboardMarkup", "ReplyKeyboardMarkup", "ReplyKeyboardRemove"],
        "ReplyMarkup",
        "A keyboard to attach to a message, or an instruction to remove or replace one.",
    ),
    (
        &[
            "InputMediaAnimation",
            "InputMediaAudio",
            "InputMediaDocument",
            "InputMediaPhoto",
            "InputMediaVideo",
            "InputMediaVoiceNote",
        ],
        "InputRichMedia",
        "A media element embedded in an outgoing rich message.",
    ),
    (&["Boolean", "Message"], "MessageOrBool", "The edited message, or `true` when it was an inline message."),
];
/// Variants share their fields, so serde can't pick one by shape; src/bot_api/raw/mod.rs implements Deserialize.
const CUSTOM_DE: [&str; 1] = ["MaybeInaccessibleMessage"];
const TYPE_DERIVE: &str = "Debug, Clone, PartialEq, Serialize, Deserialize";

static TAG: LazyLock<Regex> = LazyLock::new(|| compile(r#"(?:always|must be) [“"]?([a-z0-9_]+)[”"]?"#));
static ABBREVIATION: LazyLock<Regex> = LazyLock::new(|| compile(r"\b(?:e\.g|i\.e|etc|vs|approx)\.$"));
static URL: LazyLock<Regex> = LazyLock::new(|| compile(r"https?://[^\s,;)]*[^\s,;).]"));
static MARKER: LazyLock<Regex> = LazyLock::new(|| compile(r"^(?:[-+*#>]|\d+[.)])$"));
static CAMEL: LazyLock<Regex> = LazyLock::new(|| compile(r"[A-Z][a-z0-9]*"));

fn compile(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|e| fail(e))
}

fn fail(msg: impl Display) -> ! {
    crate::fail("gen", msg)
}

fn scalar(t: &str) -> Option<&'static str> {
    match t {
        "Integer" => Some("i64"),
        "Float" => Some("f64"),
        "Boolean" | "True" => Some("bool"),
        "String" => Some("String"),
        _ => None,
    }
}

fn known_size(name: &str) -> Option<i64> {
    SIZES.iter().find(|s| s.0 == name).map(|s| s.1)
}

fn union_variant(member: &str) -> Option<&'static str> {
    match member {
        "Boolean" | "True" => Some("Bool"),
        "String" => Some("Text"),
        "Integer" => Some("Int"),
        "Float" => Some("Float"),
        _ => None,
    }
}

// ---------- spec access ----------

fn str_at<'v>(v: &'v Value, key: &str) -> &'v str {
    v.get(key).and_then(Value::as_str).unwrap_or_else(|| fail(format!("no string `{key}` in the spec")))
}

/// The array under `key`; none at all reads as empty.
fn list_at<'v>(v: &'v Value, key: &str) -> &'v [Value] {
    v.get(key).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
}

fn strs_at<'v>(v: &'v Value, key: &str) -> Vec<&'v str> {
    list_at(v, key)
        .iter()
        .map(|s| s.as_str().unwrap_or_else(|| fail(format!("`{key}` holds a non-string in the spec"))))
        .collect()
}

// ---------- docs ----------

/// The whitespace the spec's text is split and trimmed on: Unicode's, plus the separators U+001C to U+001F, as the
/// generated files have always been written with.
fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(is_space).filter(|w| !w.is_empty())
}

fn first_sentence(text: &str) -> String {
    let text = words(text).collect::<Vec<_>>().join(" ");
    for (i, c) in text.char_indices() {
        if !matches!(c, '.' | '!' | '?') {
            continue;
        }
        // The sentence ends here if the text does, or a capital, quote or parenthesis follows after a space.
        let end = i + c.len_utf8();
        let rest = &text[end..];
        let next = rest.trim_start_matches(is_space);
        let ends = rest.is_empty()
            || (next.len() < rest.len()
                && next.starts_with(|n: char| n.is_ascii_uppercase() || matches!(n, '“' | '"' | '(')));
        if ends && !ABBREVIATION.is_match(&text[..end]) {
            return text[..end].to_string();
        }
    }
    text
}

fn escape(text: &str) -> String {
    let text =
        text.replace('\\', "\\\\").replace('[', "\\[").replace(']', "\\]").replace('<', "\\<").replace('>', "\\>");
    URL.replace_all(&text, "<${0}>").into_owned()
}

fn doc(text: &str, indent: usize) -> Vec<String> {
    let prefix = format!("{}/// ", " ".repeat(indent));
    let escaped = escape(text);
    let mut lines: Vec<Vec<&str>> = Vec::new();
    let mut line: Vec<&str> = Vec::new();
    for w in words(&escaped) {
        let len = prefix.len() + line.iter().map(|l| l.chars().count() + 1).sum::<usize>() + w.chars().count();
        if !line.is_empty() && len > WIDTH {
            lines.push(std::mem::take(&mut line));
            // A line starting with a list or heading marker would turn the doc into markdown structure.
            if MARKER.is_match(w) {
                if let Some(last) = lines.last_mut() {
                    if last.len() > 1 {
                        line.extend(last.pop());
                    }
                }
            }
        }
        line.push(w);
    }
    lines.push(line);
    lines.into_iter().map(|l| format!("{prefix}{}", l.join(" "))).collect()
}

fn type_doc(t: &Value) -> String {
    let description = list_at(t, "description").first().map_or("", |d| d.as_str().unwrap_or(""));
    let text = first_sentence(description);
    if text.is_empty() { format!("The `{}` object.", str_at(t, "name")) } else { text }
}

fn field_doc(f: &Value) -> String {
    let description = str_at(f, "description").trim_matches(is_space);
    let description = match description.strip_prefix("Optional.") {
        Some(rest) => rest.trim_start_matches(is_space),
        None => description,
    };
    let text = first_sentence(description);
    if text.is_empty() { format!("The `{}` field.", str_at(f, "name")) } else { text }
}

// ---------- model ----------

#[derive(Clone)]
enum Ir {
    Vec(Box<Ir>),
    Prim(&'static str),
    Named(String),
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Tagged,
    Untagged,
    Custom,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Tagged => "tagged",
            Kind::Untagged => "untagged",
            Kind::Custom => "custom",
        }
    }
}

struct Enum {
    name: String,
    doc: String,
    members: Vec<String>,
    unknown: bool,
    kind: Kind,
    tag: Option<String>,
    /// Each member's tag value, when tagged.
    values: HashMap<String, String>,
    variants: HashMap<String, String>,
    /// Each member's type, in member order.
    ir: Vec<(String, Ir)>,
    /// Members held in a Box.
    boxed: HashSet<String>,
}

struct Field {
    name: String,
    rust: String,
    required: bool,
    doc: String,
    ir: Ir,
    boxed: bool,
}

/// A field (struct, field) or a variant (enum, member) that holds a type by value.
#[derive(Clone)]
enum Tag {
    Field(usize, usize),
    Variant(usize, String),
}

/// Each type's by-value dependencies, not behind a Vec or a Box, with the field or variant holding each.
type Graph = Vec<(String, Vec<(String, Tag)>)>;

struct Model<'a> {
    types: &'a Map<String, Value>,
    enums: Vec<Enum>,
    enum_at: HashMap<String, usize>,
    /// The enums each member belongs to, in enum order.
    parents: HashMap<String, Vec<usize>>,
    /// Structs whose tag field their tagged enum writes instead, with that field.
    omit: HashMap<String, String>,
    structs: Vec<(String, Vec<Field>)>,
    struct_at: HashMap<String, usize>,
    size_memo: HashMap<String, i64>,
    field_boxes: Vec<(String, String)>,
}

fn camel_words(name: &str) -> Vec<String> {
    CAMEL.find_iter(name).map(|m| m.as_str().to_string()).collect()
}

/// Variant names for `members`, dropping a camel-case prefix and suffix every member shares.
fn variant_names(members: &[String]) -> Vec<String> {
    let mut names: Vec<String> =
        members
            .iter()
            .map(|m| {
                if m.starts_with("Array of ") { "Array".to_string() } else { union_variant(m).unwrap_or(m).to_string() }
            })
            .collect();
    let mut words: Vec<Vec<String>> = names.iter().map(|n| camel_words(n)).collect();
    if words.len() > 1 && words.iter().zip(&names).all(|(w, n)| w.concat() == *n) {
        let mut pre = 0;
        while words.iter().all(|w| w.len() > pre + 1) && words.iter().all(|w| w[pre] == words[0][pre]) {
            pre += 1;
        }
        for w in &mut words {
            w.drain(..pre);
        }
        let mut suf = 0;
        while words.iter().all(|w| w.len() > suf + 1)
            && words.iter().all(|w| w[w.len() - 1 - suf] == words[0][words[0].len() - 1 - suf])
        {
            suf += 1;
        }
        for w in &mut words {
            w.truncate(w.len() - suf);
        }
        names = words.iter().map(|w| w.concat()).collect();
    }
    let unique: HashSet<&String> = names.iter().collect();
    if unique.len() != names.len() || names.iter().any(|n| n == "Unknown") {
        fail(format!("variant names clash for {members:?}"));
    }
    names
}

fn base(t: &str) -> &str {
    let mut t = t;
    while let Some(rest) = t.strip_prefix("Array of ") {
        t = rest;
    }
    t
}

impl Model<'_> {
    fn is_abstract(&self, name: &str) -> bool {
        self.types.get(name).is_some_and(|t| !list_at(t, "subtypes").is_empty())
    }

    fn discriminator(&self, name: &str) -> Option<(String, String)> {
        let t = self.types.get(name)?;
        for f in list_at(t, "fields") {
            if let Some(c) = TAG.captures(str_at(f, "description")) {
                if strs_at(f, "types") == ["String"] {
                    return Some((str_at(f, "name").to_string(), c[1].to_string()));
                }
            }
        }
        None
    }

    fn new_enum(&self, name: &str, doc: String, members: Vec<String>, unknown: bool, kind: Option<Kind>) -> Enum {
        let typed: Vec<&String> = members.iter().filter(|m| self.types.contains_key(m.as_str())).collect();
        let tags: Vec<Option<(String, String)>> = typed.iter().map(|m| self.discriminator(m)).collect();
        let found: Vec<&(String, String)> = tags.iter().flatten().collect();
        // Tagged needs one tag field on every member and a distinct value each; InlineQueryResult repeats "audio".
        let unique = found.len() == tags.len()
            && found.iter().map(|t| &t.0).collect::<HashSet<_>>().len() == 1
            && found.iter().map(|t| &t.1).collect::<HashSet<_>>().len() == tags.len();
        let kind = kind.unwrap_or(if typed.len() == members.len() && unique { Kind::Tagged } else { Kind::Untagged });
        let (tag, values) = if kind == Kind::Tagged {
            let values: HashMap<String, String> =
                typed.iter().zip(&found).map(|(m, t)| (m.to_string(), t.1.clone())).collect();
            (found.first().map(|t| t.0.clone()), values)
        } else {
            (None, HashMap::new())
        };
        let variants: HashMap<String, String> = members.iter().cloned().zip(variant_names(&members)).collect();
        let name = name.to_string();
        Enum { name, doc, members, unknown, kind, tag, values, variants, ir: Vec::new(), boxed: HashSet::new() }
    }

    fn add_enum(&mut self, e: Enum) {
        self.enum_at.insert(e.name.clone(), self.enums.len());
        self.enums.push(e);
    }

    /// The enum covering the spec types `members`: the smallest abstract type, else a hand-named union.
    fn find_union(&mut self, members: &[&str]) -> String {
        if members.iter().all(|m| self.types.contains_key(*m)) {
            let mut best: Option<usize> = None;
            for (i, e) in self.enums.iter().enumerate() {
                let covers = members.iter().all(|m| e.members.iter().any(|x| x.as_str() == *m));
                if self.is_abstract(&e.name) && covers {
                    match best {
                        Some(b) if self.enums[b].members.len() <= e.members.len() => {}
                        _ => best = Some(i),
                    }
                }
            }
            if let Some(b) = best {
                return self.enums[b].name.clone();
            }
        }
        let mut key = members.to_vec();
        key.sort();
        let Some(&(_, name, doc)) = UNIONS.iter().find(|u| u.0 == key.as_slice()) else {
            fail(format!("no name for the union {members:?}; add it to UNIONS"))
        };
        if !self.enum_at.contains_key(name) {
            let e = self.new_enum(name, doc.to_string(), members.iter().map(|m| m.to_string()).collect(), false, None);
            self.add_enum(e);
        }
        name.to_string()
    }

    fn union_of(&mut self, types: &[&str]) -> Ir {
        let set: HashSet<&str> = types.iter().copied().collect();
        if set == HashSet::from(["Integer", "String"]) {
            return Ir::Named("ChatId".to_string());
        }
        if set == HashSet::from(["InputFile", "String"]) {
            return Ir::Named("InputFile".to_string());
        }
        if types.iter().all(|t| t.starts_with("Array of ")) {
            let inner: Vec<&str> = types.iter().map(|&t| t.strip_prefix("Array of ").unwrap_or(t)).collect();
            return Ir::Vec(Box::new(self.union_of(&inner)));
        }
        Ir::Named(self.find_union(types))
    }

    fn one(&self, t: &str) -> Ir {
        if let Some(inner) = t.strip_prefix("Array of ") {
            return Ir::Vec(Box::new(self.one(inner)));
        }
        if let Some(prim) = scalar(t) {
            return Ir::Prim(prim);
        }
        if t == "InputFile" {
            return Ir::Named(t.to_string());
        }
        if !self.types.contains_key(t) {
            fail(format!("unknown type {t}"));
        }
        if self.omit.contains_key(t) {
            // Alone, a struct that lost its tag field would serialize without it; its enum adds the tag back.
            let tagged = self.parents[t].iter().copied().filter(|&p| self.enums[p].kind == Kind::Tagged);
            let best = tagged.min_by_key(|&p| (!self.is_abstract(&self.enums[p].name), self.enums[p].members.len()));
            if let Some(p) = best {
                return Ir::Named(self.enums[p].name.clone());
            }
        }
        Ir::Named(t.to_string())
    }

    fn resolve(&mut self, types: &[&str]) -> Ir {
        match types {
            [] => fail("a field or method lists no types"),
            [t] => self.one(t),
            _ => self.union_of(types),
        }
    }

    fn member_ir(&self, m: &str) -> Ir {
        if scalar(m).is_some() || m.starts_with("Array of ") { self.one(m) } else { Ir::Named(m.to_string()) }
    }

    fn field(&mut self, f: &Value) -> Field {
        let name = str_at(f, "name").to_string();
        let required = f
            .get("required")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| fail(format!("field {name} has no `required`")));
        let doc = field_doc(f);
        let rust = if KEYWORDS.contains(&name.as_str()) { format!("r#{name}") } else { name.clone() };
        // Media objects type their files as String but accept attach://, which InputFile::Upload produces.
        let types = strs_at(f, "types");
        let attach = types == ["String"] && str_at(f, "description").contains("attach://");
        let ir = if attach { Ir::Named("InputFile".to_string()) } else { self.resolve(&types) };
        Field { name, rust, required, doc, ir, boxed: false }
    }

    /// What a cycle's tie break compares last: the field's name or the variant's member.
    fn tag_member(&self, tag: &Tag) -> String {
        match tag {
            Tag::Field(s, f) => self.structs[*s].1[*f].name.clone(),
            Tag::Variant(_, m) => m.clone(),
        }
    }

    // ---------- recursion ----------

    fn edges(&self) -> Graph {
        let mut graph = Graph::new();
        for (s, (name, fields)) in self.structs.iter().enumerate() {
            let edges = fields
                .iter()
                .enumerate()
                .filter_map(|(f, field)| match &field.ir {
                    Ir::Named(to) if !field.boxed => Some((to.clone(), Tag::Field(s, f))),
                    _ => None,
                })
                .collect();
            graph.push((name.clone(), edges));
        }
        for (i, e) in self.enums.iter().enumerate() {
            let edges =
                e.ir.iter()
                    .filter_map(|(m, ir)| match ir {
                        Ir::Named(to) if !e.boxed.contains(m) => Some((to.clone(), Tag::Variant(i, m.clone()))),
                        _ => None,
                    })
                    .collect();
            graph.push((e.name.clone(), edges));
        }
        graph
    }

    // ---------- sizes: stack use and clippy::large_enum_variant ----------

    fn ir_size(&mut self, ir: &Ir, boxed: bool) -> i64 {
        if boxed {
            return 8;
        }
        match ir {
            Ir::Vec(_) => 24,
            Ir::Prim(prim) => known_size(prim).unwrap_or_else(|| fail(format!("no size for {prim}"))),
            Ir::Named(name) => self.type_size(name),
        }
    }

    fn type_size(&mut self, name: &str) -> i64 {
        if let Some(size) = known_size(name) {
            return size;
        }
        if let Some(&size) = self.size_memo.get(name) {
            return size;
        }
        // Update holds a dozen optional Messages; unboxed they'd take hundreds of KB of stack to deserialize.
        let size = if let Some(s) = self.struct_at.get(name).copied() {
            let mut total = 0;
            for f in 0..self.structs[s].1.len() {
                let ir = self.structs[s].1[f].ir.clone();
                if let Ir::Named(to) = &ir {
                    if self.struct_at.contains_key(to)
                        && !self.structs[s].1[f].boxed
                        && self.type_size(to) > LARGE_FIELD
                    {
                        self.structs[s].1[f].boxed = true;
                        let field = self.structs[s].1[f].name.clone();
                        self.field_boxes.push((name.to_string(), field));
                    }
                }
                let (boxed, required) = (self.structs[s].1[f].boxed, self.structs[s].1[f].required);
                let size = self.ir_size(&ir, boxed);
                let plain = boxed || matches!(ir, Ir::Vec(_)) || matches!(ir, Ir::Prim(prim) if NICHE.contains(&prim));
                total += if required || plain { size } else { size + 8 };
            }
            (total + 7) / 8 * 8
        } else {
            let Some(&e) = self.enum_at.get(name) else { fail(format!("unknown type {name}")) };
            self.variant_sizes(e).iter().map(|v| v.1).max().unwrap_or(0) + 8
        };
        self.size_memo.insert(name.to_string(), size);
        size
    }

    /// Each variant's size in member order, then the unknown kind's (`None`) if the enum keeps one.
    fn variant_sizes(&mut self, e: usize) -> Vec<(Option<String>, i64)> {
        let mut sizes = Vec::new();
        for (m, ir) in self.enums[e].ir.clone() {
            let boxed = self.enums[e].boxed.contains(&m);
            let size = self.ir_size(&ir, boxed);
            sizes.push((Some(m), size));
        }
        if self.enums[e].unknown {
            sizes.push((None, if self.enums[e].kind == Kind::Tagged { 0 } else { VALUE_SIZE }));
        }
        sizes
    }

    // ---------- rendering ----------

    fn render_enum(&self, e: &Enum, used: &mut HashSet<String>) -> Vec<String> {
        let derive = if e.kind == Kind::Custom { "Debug, Clone, PartialEq, Serialize" } else { TYPE_DERIVE };
        let mut out = doc(&e.doc, 0);
        out.push(format!("#[derive({derive})]"));
        match &e.tag {
            Some(tag) if e.kind == Kind::Tagged => out.push(format!("#[serde(tag = \"{tag}\")]")),
            _ => out.push("#[serde(untagged)]".to_string()),
        }
        out.push(format!("pub enum {} {{", e.name));
        let mut members: Vec<&String> = e.members.iter().collect();
        if e.kind == Kind::Untagged && e.unknown {
            // serde tries untagged variants in order, so those needing the most fields go first.
            let required = |m: &String| {
                self.struct_at.get(m.as_str()).map_or(0, |&s| self.structs[s].1.iter().filter(|f| f.required).count())
            };
            members.sort_by_key(|m| Reverse(required(m)));
        }
        for m in members {
            let Some((_, ir)) = e.ir.iter().find(|(x, _)| x == m) else { fail(format!("{} has no {m}", e.name)) };
            let text = if let Some(t) = self.types.get(m.as_str()) {
                type_doc(t)
            } else if let Some(&i) = self.enum_at.get(m.as_str()) {
                self.enums[i].doc.clone()
            } else {
                match m.as_str() {
                    "String" => "Plain text.".to_string(),
                    "Boolean" | "True" => "`true`.".to_string(),
                    other => format!("A list of `{}`.", base(other)),
                }
            };
            out.extend(doc(&text, 4));
            if e.kind == Kind::Tagged {
                out.push(format!("    #[serde(rename = \"{}\")]", e.values[m.as_str()]));
            }
            out.push(format!("    {}({}),", e.variants[m.as_str()], render(ir, e.boxed.contains(m.as_str()), used)));
        }
        if e.unknown {
            out.push("    /// A kind added to the Bot API after this layer was generated.".to_string());
            if e.kind == Kind::Tagged {
                out.push("    #[serde(other)]".to_string());
                out.push("    Unknown,".to_string());
            } else {
                out.push("    Unknown(serde_json::Value),".to_string());
            }
        }
        out.push("}".to_string());
        out
    }
}

/// Edges of `graph` that lie on a cycle: both ends in one strongly connected component.
fn cyclic_edges(graph: &Graph) -> Vec<(usize, usize, Tag)> {
    let n = graph.len();
    let at: HashMap<&str, usize> = graph.iter().enumerate().map(|(i, (name, _))| (name.as_str(), i)).collect();
    let mut tarjan = Tarjan {
        graph,
        at,
        index: vec![None; n],
        low: vec![0; n],
        stack: Vec::new(),
        on_stack: vec![false; n],
        component: vec![0; n],
        counter: 0,
        components: 0,
    };
    for v in 0..n {
        if tarjan.index[v].is_none() {
            tarjan.visit(v);
        }
    }
    let mut out = Vec::new();
    for (v, (_, edges)) in graph.iter().enumerate() {
        for (to, tag) in edges {
            if let Some(&w) = tarjan.at.get(to.as_str()) {
                if tarjan.component[v] == tarjan.component[w] {
                    out.push((v, w, tag.clone()));
                }
            }
        }
    }
    out
}

/// Tarjan's strongly connected components; edges to types outside the graph are skipped.
struct Tarjan<'g> {
    graph: &'g Graph,
    at: HashMap<&'g str, usize>,
    index: Vec<Option<usize>>,
    low: Vec<usize>,
    stack: Vec<usize>,
    on_stack: Vec<bool>,
    component: Vec<usize>,
    counter: usize,
    components: usize,
}

impl Tarjan<'_> {
    fn visit(&mut self, v: usize) {
        self.index[v] = Some(self.counter);
        self.low[v] = self.counter;
        self.counter += 1;
        self.stack.push(v);
        self.on_stack[v] = true;
        let graph = self.graph;
        for (to, _) in &graph[v].1 {
            let Some(&w) = self.at.get(to.as_str()) else { continue };
            match self.index[w] {
                None => {
                    self.visit(w);
                    self.low[v] = self.low[v].min(self.low[w]);
                }
                Some(index) if self.on_stack[w] => self.low[v] = self.low[v].min(index),
                Some(_) => {}
            }
        }
        if Some(self.low[v]) == self.index[v] {
            while let Some(w) = self.stack.pop() {
                self.on_stack[w] = false;
                self.component[w] = self.components;
                if w == v {
                    break;
                }
            }
            self.components += 1;
        }
    }
}

fn render(ir: &Ir, boxed: bool, used: &mut HashSet<String>) -> String {
    let s = match ir {
        Ir::Vec(inner) => format!("Vec<{}>", render(inner, false, used)),
        Ir::Prim(prim) => prim.to_string(),
        Ir::Named(name) => {
            used.insert(name.clone());
            name.clone()
        }
    };
    if boxed { format!("Box<{s}>") } else { s }
}

fn render_struct(
    name: &str,
    docline: &str,
    fields: &[Field],
    derives: &str,
    used: &mut HashSet<String>,
) -> Vec<String> {
    let mut out = doc(docline, 0);
    out.push(format!("#[derive({derives})]"));
    if fields.is_empty() {
        out.push(format!("pub struct {name} {{}}"));
        return out;
    }
    out.push(format!("pub struct {name} {{"));
    for f in fields {
        let mut ty = render(&f.ir, f.boxed, used);
        out.extend(doc(&f.doc, 4));
        if !f.required {
            out.push("    #[serde(default, skip_serializing_if = \"Option::is_none\")]".to_string());
            ty = format!("Option<{ty}>");
        }
        out.push(format!("    pub {}: {ty},", f.rust));
    }
    out.push("}".to_string());
    out
}

fn header(version: &str, what: &str) -> Vec<String> {
    vec![
        format!("// Generated by tools/botapi (gen) from tools/botapi/spec.json ({version}); do not edit."),
        format!("//! {what}"),
        String::new(),
    ]
}

fn imports(methods: bool, used: &HashSet<String>) -> Vec<String> {
    let mut krate = Vec::new();
    if used.contains("InputFile") {
        krate.push("InputFile");
    }
    if methods {
        krate.push("Request");
    }
    krate.sort();
    let mut lines = Vec::new();
    if !krate.is_empty() {
        let names = if krate.len() == 1 { krate[0].to_string() } else { format!("{{{}}}", krate.join(", ")) };
        lines.push(format!("use crate::bot_api::{names};"));
        lines.push(String::new());
    }
    lines.push(if methods { "use serde::Serialize;" } else { "use serde::{Deserialize, Serialize};" }.to_string());
    lines.push(String::new());
    if used.contains("ChatId") {
        lines.push("use super::ChatId;".to_string());
        lines.push(String::new());
    }
    if methods {
        lines.push("use super::types::*;".to_string());
        lines.push(String::new());
    }
    lines
}

fn write(path: &Path, lines: &[String]) {
    let mut text = lines.join("\n");
    let kept = text.trim_end_matches('\n').len();
    text.truncate(kept);
    text.push('\n');
    let long: Vec<&str> = text.lines().filter(|l| l.chars().count() > WIDTH).take(3).collect();
    if !long.is_empty() {
        fail(format!("lines over {WIDTH} chars in {}: {long:?}", path.display()));
    }
    if let Err(e) = fs::write(path, &text) {
        fail(format!("{}: {e}", path.display()));
    }
}

fn upper_first(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

pub fn run() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = dir.join("../../src/bot_api/raw");
    let spec_path = dir.join("spec.json");
    let spec: Value = match fs::read_to_string(&spec_path) {
        Ok(json) => serde_json::from_str(&json).unwrap_or_else(|e| fail(format!("{}: {e}", spec_path.display()))),
        Err(e) => fail(format!("{}: {e}", spec_path.display())),
    };
    let version = str_at(&spec, "version");
    let (Some(types), Some(methods)) =
        (spec.get("types").and_then(Value::as_object), spec.get("methods").and_then(Value::as_object))
    else {
        fail("spec.json has no `types` or `methods` object")
    };

    let mut model = Model {
        types,
        enums: Vec::new(),
        enum_at: HashMap::new(),
        parents: HashMap::new(),
        omit: HashMap::new(),
        structs: Vec::new(),
        struct_at: HashMap::new(),
        size_memo: HashMap::new(),
        field_boxes: Vec::new(),
    };

    for (name, t) in types {
        let subs = strs_at(t, "subtypes");
        if subs.is_empty() {
            continue;
        }
        let doc = type_doc(t);
        let typed: Vec<String> = subs.iter().filter(|s| types.contains_key(**s)).map(|s| s.to_string()).collect();
        if typed.len() != subs.len() {
            // Plain values and object kinds mixed (RichText): an untagged enum over the plain ones and a tagged one.
            let obj = format!("{name}Object");
            let e = model.new_enum(&obj, format!("The object kinds of `{name}`."), typed, true, None);
            model.add_enum(e);
            let mut outer: Vec<String> =
                subs.iter().filter(|s| !types.contains_key(**s)).map(|s| s.to_string()).collect();
            outer.push(obj.clone());
            let mut e = model.new_enum(name, doc, outer, true, Some(Kind::Untagged));
            e.variants.insert(obj, "Object".to_string());
            model.add_enum(e);
        } else {
            let kind = CUSTOM_DE.contains(&name.as_str()).then_some(Kind::Custom);
            let e = model.new_enum(name, doc, typed, true, kind);
            model.add_enum(e);
        }
    }

    // Register every union first: they decide which structs lose their tag field.
    for t in types.values().chain(methods.values()) {
        for f in list_at(t, "fields") {
            let field_types = strs_at(f, "types");
            if field_types.len() > 1 {
                model.union_of(&field_types);
            }
        }
    }
    for m in methods.values() {
        let returns = strs_at(m, "returns");
        if returns.len() > 1 {
            model.union_of(&returns);
        }
    }

    for (i, e) in model.enums.iter().enumerate() {
        for m in &e.members {
            model.parents.entry(m.clone()).or_default().push(i);
        }
    }
    for (s, parents) in &model.parents {
        if !parents.iter().any(|&p| model.enums[p].kind == Kind::Tagged) {
            continue;
        }
        let tags: HashSet<Option<&String>> = parents.iter().map(|&p| model.enums[p].tag.as_ref()).collect();
        let tags: Vec<Option<&String>> = tags.into_iter().collect();
        let [Some(tag)] = tags.as_slice() else {
            let names: Vec<&String> = parents.iter().map(|&p| &model.enums[p].name).collect();
            fail(format!("{s} is in tagged and untagged enums, or tagged on different fields: {names:?}"))
        };
        model.omit.insert(s.clone(), tag.to_string());
    }

    for (name, t) in types {
        if !list_at(t, "subtypes").is_empty() || name == "InputFile" {
            continue;
        }
        let omit = model.omit.get(name.as_str()).cloned();
        let fields: Vec<Field> = list_at(t, "fields")
            .iter()
            .filter(|f| Some(str_at(f, "name")) != omit.as_deref())
            .map(|f| model.field(f))
            .collect();
        model.struct_at.insert(name.clone(), model.structs.len());
        model.structs.push((name.clone(), fields));
    }
    for i in 0..model.enums.len() {
        let ir: Vec<(String, Ir)> = model.enums[i].members.iter().map(|m| (m.clone(), model.member_ir(m))).collect();
        model.enums[i].ir = ir;
    }

    // Box one by-value edge per round until no type holds itself.
    let mut order: HashMap<String, usize> = HashMap::new();
    for (i, name) in types.keys().chain(model.enums.iter().map(|e| &e.name)).enumerate() {
        order.insert(name.clone(), i);
    }
    let rank = |name: &str| order.get(name).copied().unwrap_or(1 << 30);
    let mut cycle_boxes = Vec::new();
    loop {
        let graph = model.edges();
        let cycle = cyclic_edges(&graph);
        if cycle.is_empty() {
            break;
        }
        let mut out_degree: HashMap<usize, usize> = HashMap::new();
        for (v, _, _) in &cycle {
            *out_degree.entry(*v).or_default() += 1;
        }
        let variants: Vec<&(usize, usize, Tag)> = cycle.iter().filter(|e| matches!(e.2, Tag::Variant(..))).collect();
        let pick = if variants.is_empty() {
            // Box the in-cycle field that leads back to the type defined earliest, closing the cycle where it starts.
            cycle.iter().min_by_key(|e| (rank(&graph[e.1].0), rank(&graph[e.0].0), model.tag_member(&e.2)))
        } else {
            // A variant of an enum with few in-cycle variants breaks the most cycles per Box, e.g. RichText::Object.
            variants.into_iter().min_by_key(|e| (out_degree[&e.0], rank(&graph[e.0].0), model.tag_member(&e.2)))
        };
        let Some((_, _, tag)) = pick.cloned() else { break };
        match &tag {
            Tag::Field(s, f) => model.structs[*s].1[*f].boxed = true,
            Tag::Variant(e, m) => {
                model.enums[*e].boxed.insert(m.clone());
            }
        }
        cycle_boxes.push(tag);
    }

    let struct_names: Vec<String> = model.structs.iter().map(|s| s.0.clone()).collect();
    for name in &struct_names {
        model.type_size(name);
    }
    model.size_memo.clear();
    let mut size_boxes: Vec<(usize, String)> = Vec::new();
    for e in 0..model.enums.len() {
        loop {
            let mut sizes = model.variant_sizes(e);
            sizes.sort_by_key(|a| Reverse(a.1));
            let largest = match sizes.as_slice() {
                [(Some(m), a), (_, b), ..] if a - b > BOX_MARGIN => m.clone(),
                _ => break,
            };
            model.enums[e].boxed.insert(largest.clone());
            size_boxes.push((e, largest));
            model.size_memo.clear();
        }
    }

    // types.rs: structs in spec order, each abstract type's enum in its place, unions after.
    let mut used = HashSet::new();
    let mut body: Vec<String> = Vec::new();
    let mut done: HashSet<&str> = HashSet::new();
    for (name, t) in types {
        if name == "InputFile" {
            continue;
        }
        if let Some(&i) = model.enum_at.get(name.as_str()) {
            // An abstract type's helper enum (RichTextObject) follows it.
            let helpers = model.enums[i]
                .members
                .iter()
                .filter(|m| !types.contains_key(m.as_str()))
                .filter_map(|m| model.enum_at.get(m.as_str()).copied());
            for e in std::iter::once(i).chain(helpers) {
                body.push(String::new());
                body.extend(model.render_enum(&model.enums[e], &mut used));
                done.insert(&model.enums[e].name);
            }
        } else {
            let Some(&s) = model.struct_at.get(name.as_str()) else { fail(format!("no struct for {name}")) };
            body.push(String::new());
            body.extend(render_struct(name, &type_doc(t), &model.structs[s].1, TYPE_DERIVE, &mut used));
        }
    }
    for e in &model.enums {
        if !types.contains_key(e.name.as_str()) && !done.contains(e.name.as_str()) {
            body.push(String::new());
            body.extend(model.render_enum(e, &mut used));
        }
    }
    let mut lines = header(version, "The Bot API's types.");
    lines.extend(imports(false, &used));
    lines.extend(body.into_iter().skip(1));
    write(&out.join("types.rs"), &lines);

    used.clear();
    let mut body: Vec<String> = Vec::new();
    for (name, m) in methods {
        let fields: Vec<Field> = list_at(m, "fields").iter().map(|f| model.field(f)).collect();
        let rust = upper_first(name);
        let defaultable = fields.iter().all(|f| !f.required || matches!(f.ir, Ir::Vec(_) | Ir::Prim(_)));
        let derive = format!("Debug, Clone, PartialEq, {}Serialize", if defaultable { "Default, " } else { "" });
        let returns = model.resolve(&strs_at(m, "returns"));
        let response = render(&returns, false, &mut used);
        let Some(description) = list_at(m, "description").first().and_then(Value::as_str) else {
            fail(format!("{name} has no description"))
        };
        body.push(String::new());
        body.extend(render_struct(&rust, &first_sentence(description), &fields, &derive, &mut used));
        body.extend([
            String::new(),
            format!("impl Request for {rust} {{"),
            format!("    const NAME: &'static str = \"{name}\";"),
            format!("    type Response = {response};"),
            "}".to_string(),
        ]);
    }
    let mut lines = header(version, "The Bot API's methods, one struct each.");
    lines.extend(imports(true, &used));
    lines.extend(body.into_iter().skip(1));
    write(&out.join("methods.rs"), &lines);

    println!("{version}: {} structs, {} enums, {} methods", model.structs.len(), model.enums.len(), methods.len());
    for e in &model.enums {
        let how = match &e.tag {
            Some(tag) if e.kind == Kind::Tagged => format!("tag = {tag}"),
            _ => e.kind.name().to_string(),
        };
        let union = if e.unknown { "" } else { " (union)" };
        println!("  enum {}: {how}, {} variants{union}", e.name, e.members.len());
    }
    println!("  tag fields dropped: {}", model.omit.len());
    for tag in &cycle_boxes {
        match tag {
            Tag::Field(s, f) => println!("  box (cycle): {}.{}", model.structs[*s].0, model.structs[*s].1[*f].name),
            Tag::Variant(e, m) => {
                println!("  box (cycle): {}.{}", model.enums[*e].name, model.enums[*e].variants[m.as_str()])
            }
        }
    }
    for (e, m) in &size_boxes {
        println!("  box (size): {}.{}", model.enums[*e].name, model.enums[*e].variants[m.as_str()]);
    }
    for (s, f) in &model.field_boxes {
        println!("  box (large field): {s}.{f}");
    }
}
