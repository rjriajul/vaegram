//! Bot texts in several languages: each user reads the bot in the language they chose, or else in their app's.
//!
//! ```no_run
//! use vaegram::plugins::{I18n, Lang};
//! use vaegram::prelude::*;
//!
//! // Usually files of their own, read with `include_str!("en.txt")`.
//! const EN: &str = "
//! welcome = Hello, {name}!
//! saved = I will speak English.
//! apples[one] = {count} apple
//! apples = {count} apples
//! ";
//! const HI: &str = "
//! welcome = नमस्ते, {name}!
//! saved = मैं हिन्दी में बोलूँगा।
//! ";
//!
//! async fn start(msg: Message, Dep(lang): Dep<Lang>) -> Result<()> {
//!     let name = msg.from_user.as_ref().map_or("", |user| &user.first_name);
//!     msg.reply(lang.t("welcome").arg("name", name)).await?;
//!     msg.answer(lang.t("apples").count(3)).await?;
//!     Ok(())
//! }
//!
//! async fn hindi(query: CallbackQuery, Dep(i18n): Dep<I18n>) -> Result<()> {
//!     let lang = i18n.set_language(query.from_user.id, "hi").await?;
//!     query.answer().text(lang.t("saved")).await?;
//!     Ok(())
//! }
//!
//! # fn f(client: &Client) -> Result<()> {
//! client.plugin(I18n::new("en").locale("en", EN)?.locale("hi", HI)?)?;
//! let mut router = Router::new();
//! router.message().handle(filters::command("start"), start);
//! router.callback_query().handle(filters::data("hindi"), hindi);
//! client.include_router(router);
//! # Ok(()) }
//! ```
//!
//! # Which language
//!
//! The one stored with [`I18n::set_language`], else the `language_code` Telegram sends with the user, else the default
//! locale. A code without a locale of its own loses its last part until one fits: `pt-BR` uses `pt`. Case doesn't
//! matter, and `_` is the same as `-`. A key the language lacks comes from the default locale, and a key both lack is
//! shown itself, so a missing text never fails a handler.
//!
//! # Files
//!
//! ```text
//! # A comment starts at the beginning of a line.
//! welcome = Hello, {name}!
//!
//! help =
//!     An indented line continues the text above it, on a new line.
//!     Its indentation is dropped, and blank lines between two of them are kept.
//!
//! braces = Write {{ and }} for single braces.
//!
//! apples[one] = {count} apple
//! apples[other] = {count} apples
//! ```
//!
//! A key is letters, digits, `_`, `-` and `.`. A file that can't be read fails [`I18n::locale`] with the line's number.
//!
//! [`Translation::count`] picks between the forms `[one]`, `[few]`, `[many]` and `[other]` of a key by the plural
//! categories of Unicode's CLDR. `[other]` is the same as no form; every key needs it, and it stands in for the forms a
//! file leaves out. These languages have their rules:
//!
//! - `one`: `af`, `az`, `bg`, `da`, `de`, `el`, `en`, `eo`, `et`, `eu`, `fi`, `gl`, `hu`, `ka`, `kk`, `ku`, `ky`, `ml`,
//!   `mn`, `mr`, `nb`, `ne`, `nl`, `nn`, `no`, `or`, `ps`, `sd`, `so`, `sq`, `sv`, `sw`, `ta`, `te`, `tk`, `tr`, `ug`,
//!   `ur`, `uz`; for 0 too in `am`, `as`, `bn`, `fa`, `gu`, `hi`, `hy`, `kn`, `pa`, `si`, `zu`; and by the last digits
//!   in `is`, `mk`.
//! - `one`, and `many` for whole millions: `ca`, `es`, `fr`, `it`, `pt`.
//! - `one` and `few`: `bs`, `cs`, `hr`, `lt`, `ro`, `sk`, `sr`.
//! - `one`, `few` and `many`: `be`, `pl`, `ru`, `uk`.
//!
//! Every other language always uses `[other]`. That is right for those without plural forms, such as `id`, `ja`, `ko`,
//! `ms`, `th`, `vi` and `zh`, and a limit for others, such as `ar` and `he`.
//!
//! # Formatting
//!
//! A [`Translation`] given where vaegram takes text is sent as plain text whatever the parse mode, so markup in it, or
//! in a value, shows as typed. For a text written with markup call [`html`](Translation::html) or
//! [`markdown`](Translation::markdown), and don't build a `String` from it to send with a parse mode: these two escape
//! the values, so a user named `<b>` can't change the message.
//!
//! ```no_run
//! # use vaegram::{plugins::Lang, types::Message};
//! # async fn f(msg: Message, lang: Lang) -> vaegram::Result<()> {
//! // rules = Welcome, <a href="tg://user?id={id}">{name}</a>! Read the <b>rules</b>.
//! msg.reply(lang.t("rules").arg("id", 42).arg("name", "Ann <3").html()).await?;
//! # Ok(()) }
//! ```
//!
//! # Limits
//!
//! - Without [`I18n::storage`], choices live in memory: a restart loses them, and past 10,000 users the oldest choice
//!   makes room for the next.
//! - Handlers get [`Lang`] with [`Observer::handle`](crate::handlers::Observer::handle), as above. It is worked out only
//!   when it is asked for, so `ctx.data()` doesn't hold it: a middleware takes it with
//!   `Dep::<Lang>::from_context(&ctx)` of [`FromContext`](crate::handlers::FromContext).
//! - With [`I18n::storage`], only handlers and the middleware of routers get it, and no plugin's `outer_middleware`.
//! - Updates without a user, such as channel posts, get the default locale.
//! - Numbers are written as they are, without separators for thousands.

mod locale;

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use self::locale::{Locale, Piece, Texts, pieces, read, same_code};
use crate::dialogue::{DialogueKey, DialogueRecord, DialogueStorage};
use crate::errors::{Error, Result};
use crate::escape_html;
use crate::handlers::{Next, UpdateContext, UpdateKind};
use crate::plugins::{Plugin, Setup};
use crate::types::{
    BotSubscriptionUpdated, BusinessConnection, ChatActionUpdated, ChatJoinRequest, ChatMemberUpdated,
    ChosenInlineResult, EphemeralMessage, GuestMessage, InlineQuery, ManagedBotUpdated, MessageReactionUpdated,
    MessageText, PollAnswer, PreCheckoutQuery, PurchasedPaidMedia, SharedWidgetQuery, ShippingQuery, Story, Text, User,
    UserStatusUpdated, WidgetQuery,
};

/// How many users' choices are kept in memory; the oldest choice makes room for the next.
const MAX_CHOICES: usize = 10_000;

/// The namespace of the choices in a [`DialogueStorage`].
const NAMESPACE: &str = "vg:i18n";

/// The plugin with a bot's texts in several languages. The [module docs](self) have an example.
///
/// It is also what handlers take as `Dep<I18n>`: a clone is cheap, and shares the users' choices.
#[derive(Clone)]
#[must_use = "a plugin does nothing until it is added with `Client::plugin`"]
pub struct I18n {
    /// The default locale first, there from the start.
    locales: Arc<Vec<Locale>>,
    choices: Choices,
}

#[derive(Clone)]
enum Choices {
    Memory(Arc<Mutex<Memory>>),
    Storage(Arc<dyn DialogueStorage<String>>),
}

/// The code of the locale each user chose, with the number of the choice, which tells the oldest.
#[derive(Default)]
struct Memory {
    chosen: HashMap<i64, (u64, Arc<str>)>,
    last: u64,
}

impl Memory {
    fn choose(&mut self, user_id: i64, code: Arc<str>) {
        if self.chosen.len() >= MAX_CHOICES && !self.chosen.contains_key(&user_id) {
            let oldest = self.chosen.iter().min_by_key(|(_, (number, _))| *number).map(|(id, _)| *id);
            if let Some(id) = oldest {
                self.chosen.remove(&id);
            }
        }
        self.last += 1;
        self.chosen.insert(user_id, (self.last, code));
    }
}

fn lock(memory: &Mutex<Memory>) -> MutexGuard<'_, Memory> {
    memory.lock().unwrap_or_else(PoisonError::into_inner)
}

fn storage_key(user_id: i64) -> DialogueKey {
    DialogueKey::new(NAMESPACE, 0, user_id)
}

impl I18n {
    /// A plugin without texts yet, whose default locale is `default`, such as `"en"`. Add that locale's texts and the
    /// others' with [`locale`](Self::locale).
    pub fn new(default: &str) -> Self {
        I18n { locales: Arc::new(vec![Locale::new(default, Texts::new())]), choices: Choices::Memory(Arc::default()) }
    }

    /// Adds the texts in `file`, the content of a file in the [module docs](self#files)' format, to the locale `code`,
    /// such as `"hi"` or `"pt-BR"`. A locale may have several files; a key given again replaces the earlier one.
    ///
    /// Fails when the file can't be read, with an error that names the locale and the line.
    pub fn locale(mut self, code: &str, file: &str) -> Result<Self> {
        if code.is_empty() || !code.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')) {
            return Err(Error::InvalidArgument("a locale's code is letters, digits and `-`, such as `en` or `pt-BR`"));
        }
        let texts = read(file).map_err(|(line, why)| Error::other(format!("locale {code}, line {line}: {why}")))?;
        let locales = Arc::make_mut(&mut self.locales);
        match locales.iter_mut().find(|locale| same_code(&locale.code, code)) {
            Some(locale) => locale.texts.extend(texts),
            None => locales.push(Locale::new(code, texts)),
        }
        Ok(self)
    }

    /// Keeps the users' choices in `storage` in place of memory, so they survive a restart: `JsonFileStorage` (feature
    /// `dialogue-json`) for a file, or a [`DialogueStorage`] of your own. It may be one the bot's dialogues use too,
    /// shared as an `Arc`: the choices are under the namespace `vg:i18n`. It is asked once for every update a handler
    /// takes.
    ///
    /// When it fails on an update, the user gets their app's language, and the client's
    /// [`on_event`](crate::Client::on_event) the error as
    /// [`ClientEvent::StorageFailed`](crate::enums::ClientEvent::StorageFailed).
    pub fn storage(mut self, storage: impl DialogueStorage<String>) -> Self {
        self.choices = Choices::Storage(Arc::new(storage));
        self
    }

    /// Stores `code` as the language the user chose, from now on and in every chat. Returns that language, to answer in
    /// it: the handler's own [`Lang`] is still the one from before.
    ///
    /// Fails when no locale fits `code`, so it may come straight from a button or a command, and when the storage does.
    pub async fn set_language(&self, user_id: i64, code: &str) -> Result<Lang> {
        let own = self.find(code).ok_or(Error::InvalidArgument("there is no locale for this language code"))?;
        let chosen = self.locales[own].code.clone();
        match &self.choices {
            Choices::Memory(memory) => lock(memory).choose(user_id, chosen),
            Choices::Storage(storage) => {
                storage.set(&storage_key(user_id), DialogueRecord::new(chosen.to_string())).await?;
            }
        }
        Ok(self.pick(Some(own), None))
    }

    /// The language of a user outside a handler, such as for a reminder: the one they chose, else the best for
    /// `language_code`, else the default. Fails when the storage does.
    pub async fn language(&self, user_id: i64, language_code: Option<&str>) -> Result<Lang> {
        Ok(self.pick(self.chosen(user_id).await?, language_code))
    }

    /// The locale the user chose, if it is still there.
    async fn chosen(&self, user_id: i64) -> io::Result<Option<usize>> {
        Ok(match &self.choices {
            Choices::Memory(memory) => self.remembered(memory, user_id),
            Choices::Storage(storage) => {
                let record: Option<DialogueRecord<String>> = storage.get(&storage_key(user_id)).await?;
                record.and_then(|record| self.find(&record.state))
            }
        })
    }

    fn remembered(&self, memory: &Mutex<Memory>, user_id: i64) -> Option<usize> {
        lock(memory).chosen.get(&user_id).and_then(|(_, code)| self.find(code))
    }

    fn pick(&self, chosen: Option<usize>, language_code: Option<&str>) -> Lang {
        let own = chosen.or_else(|| self.find(language_code?)).unwrap_or(0);
        Lang { locales: self.locales.clone(), own }
    }

    /// The locale for `code`, or for `code` without its last parts.
    fn find(&self, mut code: &str) -> Option<usize> {
        loop {
            if let Some(found) = self.locales.iter().position(|locale| same_code(&locale.code, code)) {
                return Some(found);
            }
            code = &code[..code.rfind(['-', '_'])?];
        }
    }

    /// The language for the handlers of an update, with the choices in a storage.
    async fn of(&self, ctx: &UpdateContext) -> Lang {
        let Some(user) = sender(ctx) else { return self.pick(None, None) };
        let chosen = self.chosen(user.id).await.unwrap_or_else(|error| {
            let message = format!("reading the language of user {} failed: {error}", user.id);
            ctx.client().0.events.storage_failed(error.kind(), message);
            None
        });
        self.pick(chosen, user.language_code.as_deref())
    }
}

impl fmt::Debug for I18n {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let codes: Vec<&str> = self.locales.iter().map(|locale| &*locale.code).collect();
        f.debug_struct("I18n").field("locales", &codes).finish_non_exhaustive()
    }
}

impl Plugin for I18n {
    fn name(&self) -> &str {
        "i18n"
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        if self.locales[0].texts.is_empty() {
            return Err(Error::InvalidArgument(
                "I18n has no texts for its default locale: add them with `locale`, under the code given to `new`",
            ));
        }
        let i18n = self.clone();
        match &self.choices {
            // Nothing to wait for, so the language is only looked up for a handler that takes it.
            Choices::Memory(memory) => {
                let memory = memory.clone();
                setup.provide_with(move |ctx: &UpdateContext| {
                    let user = sender(ctx);
                    let chosen = user.and_then(|user| i18n.remembered(&memory, user.id));
                    i18n.pick(chosen, user.and_then(|user| user.language_code.as_deref()))
                });
            }
            Choices::Storage(_) => {
                setup.around_handlers(move |mut ctx: UpdateContext, next: Next| {
                    let i18n = i18n.clone();
                    async move {
                        let lang = i18n.of(&ctx).await;
                        ctx.provide(lang);
                        next.run(ctx).await
                    }
                });
            }
        }
        setup.provide(self);
        Ok(())
    }
}

/// The user behind an update, as [`UpdateContext::user_id`] names them.
fn sender(ctx: &UpdateContext) -> Option<&User> {
    match ctx.kind() {
        UpdateKind::Message
        | UpdateKind::EditedMessage
        | UpdateKind::BusinessMessage
        | UpdateKind::EditedBusinessMessage => ctx.message()?.from_user.as_deref(),
        UpdateKind::CallbackQuery => Some(&ctx.callback_query()?.from_user),
        UpdateKind::WidgetQuery => Some(&ctx.event::<WidgetQuery>()?.from_user),
        UpdateKind::SharedWidgetQuery => Some(&ctx.event::<SharedWidgetQuery>()?.from_user),
        UpdateKind::InlineQuery => Some(&ctx.event::<InlineQuery>()?.from_user),
        UpdateKind::ChosenInlineResult => Some(&ctx.event::<ChosenInlineResult>()?.from_user),
        UpdateKind::ChatJoinRequest => Some(&ctx.event::<ChatJoinRequest>()?.from_user),
        UpdateKind::ShippingQuery => Some(&ctx.event::<ShippingQuery>()?.from_user),
        UpdateKind::PreCheckoutQuery => Some(&ctx.event::<PreCheckoutQuery>()?.from_user),
        UpdateKind::PurchasedPaidMedia => Some(&ctx.event::<PurchasedPaidMedia>()?.from_user),
        UpdateKind::ChatMemberUpdated | UpdateKind::MyChatMember => Some(&ctx.event::<ChatMemberUpdated>()?.from_user),
        UpdateKind::BotSubscriptionUpdated => Some(&ctx.event::<BotSubscriptionUpdated>()?.user),
        UpdateKind::ManagedBot => Some(&ctx.event::<ManagedBotUpdated>()?.user),
        UpdateKind::BusinessConnection => Some(&ctx.event::<BusinessConnection>()?.user),
        UpdateKind::UserStatus => Some(&ctx.event::<UserStatusUpdated>()?.user),
        UpdateKind::EphemeralMessage | UpdateKind::EditedEphemeralMessage => {
            ctx.event::<EphemeralMessage>()?.from_user.as_ref()
        }
        UpdateKind::Story => ctx.event::<Story>()?.from_user.as_ref(),
        UpdateKind::ChatAction => ctx.event::<ChatActionUpdated>()?.from_user.as_ref(),
        UpdateKind::MessageReaction => ctx.event::<MessageReactionUpdated>()?.user.as_ref(),
        UpdateKind::PollAnswer => ctx.event::<PollAnswer>()?.user.as_ref(),
        UpdateKind::GuestMessage => {
            let guest = ctx.event::<GuestMessage>()?;
            guest.message.from_user.as_deref().or(guest.caller_user.as_ref())
        }
        _ => None,
    }
}

/// The language of the user an update comes from, which handlers take as `Dep<Lang>`. A clone is cheap.
#[derive(Clone)]
pub struct Lang {
    /// The default locale first.
    locales: Arc<Vec<Locale>>,
    own: usize,
}

impl Lang {
    /// The text under `key`, to give values and then send. It borrows this `Lang`.
    pub fn t<'a>(&'a self, key: &'a str) -> Translation<'a> {
        Translation { lang: self, key, count: None, values: Vec::new() }
    }

    /// The code of the language's locale, as it was given to [`I18n`]: `pt` for a user whose app says `pt-BR`, when
    /// `pt` is the locale they get.
    pub fn code(&self) -> &str {
        &self.locales[self.own].code
    }
}

impl fmt::Debug for Lang {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Lang").field(&self.code()).finish()
    }
}

/// A text from [`Lang::t`]. Give its placeholders values with [`arg`](Self::arg) and [`count`](Self::count), then use
/// it where vaegram takes text: a message, a caption, a button's label, a callback answer.
///
/// It becomes plain text there, whatever the parse mode; [`html`](Self::html) and [`markdown`](Self::markdown) read it
/// with its markup. A placeholder that got no value stays as written.
#[derive(Clone, Debug)]
#[must_use = "a translation does nothing until it is sent or turned into text"]
pub struct Translation<'a> {
    lang: &'a Lang,
    key: &'a str,
    count: Option<i64>,
    values: Vec<(&'a str, String)>,
}

impl<'a> Translation<'a> {
    /// Puts `value` in place of `{name}`. Given twice for one name, the last wins.
    pub fn arg(mut self, name: &'a str, value: impl fmt::Display) -> Self {
        self.values.push((name, value.to_string()));
        self
    }

    /// Picks the text's plural form for `count`, and puts the number in place of `{count}`. To show it another way,
    /// give `count` with [`arg`](Self::arg) after this.
    pub fn count(mut self, count: i64) -> Self {
        self.count = Some(count);
        self.arg("count", count)
    }

    /// The text read as HTML, with the values escaped, also in an attribute in double quotes, such as
    /// `<a href="{url}">`.
    pub fn html(self) -> Text {
        match self.source() {
            Some(source) => Text::from_html(&self.fill(source, true)),
            None => Text::new().plain(self.key),
        }
    }

    /// The text read as Markdown, with the values left as they are typed, also inside code and a link's address.
    pub fn markdown(self) -> Text {
        match self.source() {
            // Filled in as HTML: Markdown has no escapes inside code.
            Some(source) => Text::from_html(&self.fill(&Text::from_markdown(source).to_html(), true)),
            None => Text::new().plain(self.key),
        }
    }

    /// The text as its file has it, from the user's language or else the default locale.
    fn source(&self) -> Option<&'a str> {
        let locales: &'a [Locale] = &self.lang.locales;
        [self.lang.own, 0].into_iter().find_map(|index| locales[index].text(self.key, self.count))
    }

    fn plain(&self) -> String {
        self.source().map_or_else(|| self.key.to_owned(), |source| self.fill(source, false))
    }

    fn fill(&self, source: &str, html: bool) -> String {
        let mut out = String::with_capacity(source.len());
        for piece in pieces(source) {
            match piece {
                Piece::Text(text) | Piece::Stray(text) => out.push_str(text),
                Piece::Name(name) => match self.values.iter().rev().find(|(given, _)| *given == name) {
                    Some((_, value)) if html => out.push_str(&escape_html(value)),
                    Some((_, value)) => out.push_str(value),
                    None => out.extend(["{", name, "}"]),
                },
            }
        }
        out
    }
}

/// The plain text.
impl fmt::Display for Translation<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.plain())
    }
}

impl From<Translation<'_>> for String {
    fn from(translation: Translation<'_>) -> Self {
        translation.plain()
    }
}

/// Plain text, which no parse mode reads again.
impl From<Translation<'_>> for Text {
    fn from(translation: Translation<'_>) -> Self {
        // `plain` marks it as built: a `Text` made straight from a string would be parsed with the client's mode.
        Text::new().plain(translation.plain())
    }
}

/// Plain text, which no parse mode reads again.
impl From<Translation<'_>> for MessageText {
    fn from(translation: Translation<'_>) -> Self {
        MessageText::Text(translation.into())
    }
}
