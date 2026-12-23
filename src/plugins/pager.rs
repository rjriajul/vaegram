//! Long lists on pages, turned with ‹ 1/9 › buttons under the message.
//!
//! ```no_run
//! use vaegram::plugins::{Page, PageRequest, Pager};
//! use vaegram::prelude::*;
//!
//! async fn users(request: PageRequest) -> Result<Page> {
//!     let all = ["Ann", "Bo", "Cy"];
//!     let names = all.iter().skip(request.page * request.page_size).take(request.page_size);
//!     Ok(Page::new(names.copied().collect::<Vec<_>>().join("\n"), all.len()))
//! }
//!
//! # fn f(client: &Client) -> Result<()> {
//! let list = Pager::new("users", 10, users);
//! let pager = list.handle();
//! client.plugin(list)?;
//! client.on_message(filters::command("users"), move |msg| {
//!     let pager = pager.clone();
//!     async move { pager.send(msg.chat.id).await }
//! });
//! # Ok(()) }
//! ```
//!
//! Nothing is stored: the page, the argument and the owner ride in each button's callback data, so the buttons keep
//! working after a restart.
//!
//! Limits:
//! - A modified app can send data that no button holds. Treat [`PageRequest::page`] and [`PageRequest::arg`] as
//!   input, and check [`PageRequest::user_id`] in the loader before showing what not everyone may see.
//!   [`owner_only`](Pager::owner_only) stops other people using the buttons, but it can't stop made-up data.
//! - Pages go up to the millionth.
//! - A list can't be sent to a forum topic, through a business connection or as an inline message.
//! - Two quick presses load side by side, and the message shows the one that finished last.

use std::fmt;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, Weak};

use crate::Client;
use crate::client::Inner;
use crate::errors::{Error, Result};
use crate::filters;
use crate::handlers::Router;
use crate::plugins::{Plugin, Setup};
use crate::types::{CallbackQuery, InlineKeyboardButton, InlineKeyboardMarkup, Message, PeerRef, Text};

/// What a plugin name of a pager starts with.
const KIND: &str = "pager:";
/// The last page a button can name.
const MAX_PAGE: usize = 999_999;
/// What Telegram takes as callback data, in bytes.
const MAX_DATA: usize = 64;

type Loading = Pin<Box<dyn Future<Output = Result<Page>> + Send>>;
type Loader = Arc<dyn Fn(PageRequest) -> Loading + Send + Sync>;

/// The page a pager asks its loader for.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PageRequest {
    /// The page, from 0.
    pub page: usize,
    /// How many items a page holds, as given to [`Pager::new`].
    pub page_size: usize,
    /// The chat the list is shown in.
    pub chat_id: i64,
    /// Who pressed the button. For the first page it is the user named with [`SendPage::user`], else the other side
    /// of a private chat, else `None`.
    pub user_id: Option<i64>,
    /// The argument given with [`SendPage::arg`].
    pub arg: Option<String>,
}

/// What a page shows, as a pager's loader returns it.
#[derive(Clone, Debug)]
#[must_use = "a loader returns its page"]
pub struct Page {
    text: Text,
    end: End,
    rows: Vec<Vec<InlineKeyboardButton>>,
}

/// What is known about where the list ends.
#[derive(Clone, Copy, Debug)]
enum End {
    Total(usize),
    Next(bool),
}

impl Page {
    /// A page of a list of `total` items. A `total` of 0 shows the pager's [empty text](Pager::empty_text) in place
    /// of `text`.
    ///
    /// A plain string is read with the client's parse mode, as [`Client::send_message`] reads it: for names and
    /// other input use `Text::new().plain(..)`, which nothing parses.
    pub fn new(text: impl Into<Text>, total: usize) -> Self {
        Page { text: text.into(), end: End::Total(total), rows: Vec::new() }
    }

    /// A page of a list whose length isn't known, and whether another page follows. When the page asked for holds
    /// nothing, return `Page::new("", 0)`: the pager then goes back a page, and to the first one after that.
    pub fn unknown_total(text: impl Into<Text>, has_next: bool) -> Self {
        Page { text: text.into(), end: End::Next(has_next), rows: Vec::new() }
    }

    /// Adds a row of buttons of your own above the page buttons. Their presses go to your handlers, so their
    /// callback data must not start with `vg:pager:`.
    pub fn row(mut self, buttons: impl IntoIterator<Item = InlineKeyboardButton>) -> Self {
        let row: Vec<_> = buttons.into_iter().collect();
        if !row.is_empty() {
            self.rows.push(row);
        }
        self
    }
}

/// The plugin that shows one kind of list in pages. The [module docs](self) have an example.
///
/// A bot may add several: each has its own name, and is called `pager:<name>` as a plugin.
#[must_use = "add it with client.plugin(..)"]
pub struct Pager {
    plugin_name: String,
    settings: Settings,
    slot: Slot,
}

impl Pager {
    /// A pager called `name` (1 to 16 of `a-z`, `0-9` and `_`) with `page_size` items a page (1 to 1000), whose
    /// pages `load` makes. The name is part of the buttons' data: renaming a pager stops the buttons sent before.
    pub fn new<F, Fut>(name: &str, page_size: usize, load: F) -> Self
    where
        F: Fn(PageRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Page>> + Send + 'static,
    {
        let plugin_name = format!("{KIND}{name}");
        let settings = Settings {
            prefix: format!("vg:{plugin_name}:"),
            page_size,
            load: Arc::new(move |request| Box::pin(load(request)) as Loading),
            owner_only: false,
            empty_text: "Nothing here yet.".into(),
            owner_alert: "Only the person who asked for this list can turn its pages.".into(),
        };
        Pager { plugin_name, settings, slot: Slot::default() }
    }

    /// Lets only the user a list was sent for turn its pages; anyone else gets [an alert](Self::owner_alert). That
    /// user is the other side of a private chat; in a group or channel name them with [`SendPage::user`]. Without
    /// this anyone who sees the message may turn its pages.
    pub fn owner_only(mut self) -> Self {
        self.settings.owner_only = true;
        self
    }

    /// What is shown, without buttons, when the list has no items. "Nothing here yet." unless set.
    pub fn empty_text(mut self, text: impl Into<Text>) -> Self {
        self.settings.empty_text = text.into();
        self
    }

    /// What someone else reads when they press a button of an [`owner_only`](Self::owner_only) list, up to 200
    /// characters.
    pub fn owner_alert(mut self, text: impl Into<String>) -> Self {
        self.settings.owner_alert = text.into();
        self
    }

    /// What sends this pager's lists. Take it before adding the pager to the client; it works once the pager is
    /// added.
    #[must_use]
    pub fn handle(&self) -> PagerHandle {
        PagerHandle(self.slot.clone())
    }
}

impl fmt::Debug for Pager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pager")
            .field("name", &self.plugin_name)
            .field("page_size", &self.settings.page_size)
            .field("owner_only", &self.settings.owner_only)
            .finish_non_exhaustive()
    }
}

impl Plugin for Pager {
    fn name(&self) -> &str {
        &self.plugin_name
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        let name = &self.plugin_name.as_bytes()[KIND.len()..];
        if !(1..=16).contains(&name.len()) || !name.iter().all(|&b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_')) {
            return Err(Error::InvalidArgument("a pager's name must be 1 to 16 characters of a-z, 0-9 and _"));
        }
        if !(1..=1000).contains(&self.settings.page_size) {
            return Err(Error::InvalidArgument("a pager's page_size must be 1 to 1000"));
        }
        if self.settings.empty_text.is_empty() {
            return Err(Error::InvalidArgument("a pager's empty_text can't be empty: give it a sentence"));
        }
        if self.settings.owner_alert.chars().count() > 200 {
            return Err(Error::InvalidArgument("a pager's owner_alert must be 200 characters or fewer"));
        }
        let settings = Arc::new(self.settings);
        // A `Pager` is added once, so its slot is still empty.
        let _ = self.slot.set((Arc::downgrade(&setup.client().0), settings.clone()));
        let mut router = Router::new();
        router.on_callback_query(filters::data_prefix(&settings.prefix), move |query: CallbackQuery| {
            let settings = settings.clone();
            async move { settings.press(query).await }
        });
        setup.include_router(router).stop();
        Ok(())
    }
}

/// The client and settings of a pager once it is added. The client is held weakly: a handler that keeps a handle
/// would otherwise keep its own client alive for good.
type Slot = Arc<OnceLock<(Weak<Inner>, Arc<Settings>)>>;

/// Sends the lists of a [`Pager`], from [`Pager::handle`]. Clones are cheap.
#[derive(Clone)]
pub struct PagerHandle(Slot);

impl PagerHandle {
    /// Sends the first page of the list to `chat_id`. Awaiting it gives the sent [`Message`].
    ///
    /// Fails with `Error::InvalidArgument` before the pager is added to a client, for an argument too long for a
    /// button, and for an [`owner_only`](Pager::owner_only) pager in a group or channel with no
    /// [`user`](SendPage::user).
    pub fn send(&self, chat_id: impl Into<PeerRef>) -> SendPage<'_> {
        SendPage { pager: self, chat_id: chat_id.into(), arg: None, user_id: None }
    }
}

impl fmt::Debug for PagerHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PagerHandle").finish_non_exhaustive()
    }
}

/// A list about to be sent, from [`PagerHandle::send`].
#[derive(Debug)]
#[must_use = "a request does nothing until it is awaited"]
pub struct SendPage<'a> {
    pager: &'a PagerHandle,
    chat_id: PeerRef,
    arg: Option<String>,
    user_id: Option<i64>,
}

impl SendPage<'_> {
    /// A short value the loader gets with every page, such as a filter. It rides in the buttons' data, which leaves
    /// it at least 10 bytes, and more the shorter the pager's name and without [`owner_only`](Pager::owner_only).
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.arg = Some(arg.into());
        self
    }

    /// The user the list is for: the loader's [`user_id`](PageRequest::user_id) for the first page, and the owner of
    /// an [`owner_only`](Pager::owner_only) list.
    pub fn user(mut self, user_id: i64) -> Self {
        self.user_id = Some(user_id);
        self
    }

    async fn send(self) -> Result<Message> {
        let (client, settings) =
            self.pager.0.get().ok_or(Error::InvalidArgument("add the pager with client.plugin before sending"))?;
        let client = client.upgrade().ok_or(Error::InvalidArgument("the pager's client is gone"))?;
        let client = Client(client, None);
        let (chat_id, _) = client.resolve(&self.chat_id).await?;
        let user_id = self.user_id.or((chat_id > 0).then_some(chat_id));
        let owner = if settings.owner_only {
            let needs_user = "an owner_only pager needs .user(id) when sending to a group or channel";
            Some(user_id.ok_or(Error::InvalidArgument(needs_user))?)
        } else {
            None
        };
        let arg = self.arg.as_deref().filter(|arg| !arg.is_empty());
        if !settings.fits(owner, arg) {
            return Err(Error::InvalidArgument("the pager argument is too long for a button: pass a shorter one"));
        }
        let request =
            PageRequest { page: 0, page_size: settings.page_size, chat_id, user_id, arg: arg.map(str::to_owned) };
        let (page, loaded) = settings.load(request).await?;
        let (text, keyboard) = settings.render(page, loaded, owner, arg);
        let send = client.send_message(chat_id, text);
        match keyboard {
            Some(keyboard) => send.reply_markup(keyboard).await,
            None => send.await,
        }
    }
}

impl<'a> IntoFuture for SendPage<'a> {
    type Output = Result<Message>;
    type IntoFuture = Pin<Box<dyn Future<Output = Result<Message>> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.send())
    }
}

struct Settings {
    /// `vg:pager:<name>:`, what every button's data starts with. The button with the page's number is this alone.
    prefix: String,
    page_size: usize,
    load: Loader,
    owner_only: bool,
    empty_text: Text,
    owner_alert: String,
}

impl Settings {
    fn data(&self, page: usize, owner: Option<i64>, arg: Option<&str>) -> String {
        let owner = owner.map(|id| id.to_string()).unwrap_or_default();
        format!("{}{page}:{owner}:{}", self.prefix, arg.unwrap_or_default())
    }

    /// Whether the buttons of every page can carry `owner` and `arg`.
    fn fits(&self, owner: Option<i64>, arg: Option<&str>) -> bool {
        self.data(MAX_PAGE, owner, arg).len() <= MAX_DATA
    }

    /// The page, owner and argument in a button's data. `None` for the page number's button and for data this pager
    /// didn't write.
    fn read<'d>(&self, data: &'d str) -> Option<(usize, Option<i64>, Option<&'d str>)> {
        let mut parts = data.strip_prefix(self.prefix.as_str())?.splitn(3, ':');
        let page = parts.next()?.parse().ok().filter(|&page| page <= MAX_PAGE)?;
        let owner = match parts.next()? {
            "" => None,
            id => Some(id.parse().ok()?),
        };
        let arg = Some(parts.next()?).filter(|arg| !arg.is_empty());
        let complete = owner.is_some() || !self.owner_only;
        (complete && self.fits(owner, arg)).then_some((page, owner, arg))
    }

    /// Loads the page `request` asks for, or an earlier one when the list no longer reaches it, and says which.
    async fn load(&self, mut request: PageRequest) -> Result<(usize, Page)> {
        let mut page = (self.load)(request.clone()).await?;
        match page.end {
            End::Total(0) if request.page > 0 => {
                // How far the list now reaches isn't known: the page before is the likely one, else the first.
                request.page -= 1;
                page = (self.load)(request.clone()).await?;
                if matches!(page.end, End::Total(0)) && request.page > 0 {
                    request.page = 0;
                    page = (self.load)(request.clone()).await?;
                }
            }
            End::Total(total) if total > 0 => {
                let last = (total - 1) / self.page_size;
                if request.page > last {
                    request.page = last;
                    page = (self.load)(request.clone()).await?;
                }
            }
            _ => {}
        }
        Ok((request.page, page))
    }

    /// The text and keyboard of `loaded`, shown as page `page`.
    fn render(
        &self,
        page: usize,
        loaded: Page,
        owner: Option<i64>,
        arg: Option<&str>,
    ) -> (Text, Option<InlineKeyboardMarkup>) {
        let (page, pages, has_next) = match loaded.end {
            End::Total(0) => return (self.empty_text.clone(), None),
            End::Total(total) => {
                let pages = total.div_ceil(self.page_size);
                // The list may have shrunk again since `load` looked.
                let page = page.min(pages - 1);
                (page, Some(pages), page + 1 < pages)
            }
            End::Next(has_next) => (page, None, has_next),
        };
        let has_next = has_next && page < MAX_PAGE;
        let mut rows = loaded.rows;
        if page > 0 || has_next {
            let mut row = Vec::with_capacity(3);
            if page > 0 {
                row.push(InlineKeyboardButton::callback("‹", self.data(page - 1, owner, arg)));
            }
            let number = match pages {
                Some(pages) => format!("{}/{pages}", page + 1),
                None => (page + 1).to_string(),
            };
            row.push(InlineKeyboardButton::callback(number, self.prefix.as_str()));
            if has_next {
                row.push(InlineKeyboardButton::callback("›", self.data(page + 1, owner, arg)));
            }
            rows.push(row);
        }
        (loaded.text, (!rows.is_empty()).then(|| InlineKeyboardMarkup::new(rows)))
    }

    async fn press(&self, query: CallbackQuery) -> Result<()> {
        let button = self.read(&query.data);
        // An inline message has no chat, and this pager sends none.
        let (Some((page, owner, arg)), Some(chat_id)) = (button, query.chat().map(|chat| chat.id)) else {
            return query.answer().await;
        };
        if owner.is_some_and(|owner| owner != query.from_user.id) {
            return query.answer().text(self.owner_alert.as_str()).alert().await;
        }
        // Answered before loading: Telegram takes an answer for a few seconds only, and a loader may need longer.
        let answered = query.answer().await;
        let request = PageRequest {
            page,
            page_size: self.page_size,
            chat_id,
            user_id: Some(query.from_user.id),
            arg: arg.map(str::to_owned),
        };
        let (page, loaded) = self.load(request).await?;
        let (text, keyboard) = self.render(page, loaded, owner, arg);
        // An edit without a keyboard takes the old one off.
        let mut edit = query.edit_message_text(text);
        if let Some(keyboard) = keyboard {
            edit = edit.reply_markup(keyboard);
        }
        match edit.await {
            Err(error) if !error.is_message_not_modified() => Err(error),
            _ => answered,
        }
    }
}
