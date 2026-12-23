use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::errors::{Error, Result};
use crate::handlers::{Endpoint, Handler, UpdateContext};
use crate::types::{CallbackQuery, InlineAction, InlineKeyboardButton, InlineKeyboardMarkup, MessageText};

/// What the callback data of every menu starts with; the root's id follows.
const PREFIX: &str = "vg:menus:";

/// A page of an inline menu, and the tree below it.
///
/// Build it with the methods that follow [`new`](Self::new), then install the root with
/// [`Menus`](super::Menus). Cloning a page is cheap: the tree is shared. Every page id is unique in the tree.
#[derive(Clone)]
#[must_use = "a menu does nothing until it is installed with Client::plugin"]
pub struct Menu {
    node: Arc<Node>,
    state: Arc<State>,
}

#[derive(Clone)]
struct Node {
    id: String,
    root: String,
    text: Option<MessageText>,
    entries: Vec<Entry>,
    parent: Option<String>,
}

#[derive(Clone)]
enum Entry {
    Row,
    Handler { text: String, payload: Option<String>, handler: Endpoint },
    Submenu { text: String, child: Menu },
    Back { text: String },
    Extra(InlineKeyboardButton),
}

/// What the pages of one tree, and their clones, share.
struct State {
    installed: AtomicBool,
    fingerprint: AtomicBool,
    auto_answer: AtomicBool,
}

/// What a press of one of the menu's buttons does.
pub(super) enum Resolved {
    Handler { page: Menu, payload: String, handler: Endpoint },
    Show(Menu),
}

impl Menu {
    /// A page named `id`, which can't contain `/`. The root's id tells the bot's menus apart. Ids are part of every
    /// button's 64 bytes of callback data, so keep them short.
    pub fn new(id: impl Into<String>) -> Self {
        let id = id.into();
        Menu {
            node: Arc::new(Node { root: id.clone(), id, text: None, entries: Vec::new(), parent: None }),
            state: Arc::new(State {
                installed: AtomicBool::new(false),
                fingerprint: AtomicBool::new(false),
                auto_answer: AtomicBool::new(true),
            }),
        }
    }

    /// Sets the text the message gets when a press shows this page. Without one, the message keeps the text it has.
    pub fn text(mut self, text: impl Into<MessageText>) -> Self {
        self.node_mut().text = Some(text.into());
        self
    }

    /// Adds a button that runs `handler` when pressed. The handler takes the [`CallbackQuery`] first, then what any
    /// handler can take, and a `Dep<MenuPress>` with the [`MenuPress`](super::MenuPress).
    pub fn button<H, A>(self, text: impl Into<String>, handler: H) -> Self
    where
        H: Handler<CallbackQuery, A>,
        A: 'static,
    {
        self.handler(text.into(), None, handler)
    }

    /// Adds a button that runs `handler` with `payload`, which it reads with
    /// [`MenuPress::payload`](super::MenuPress::payload). The payload may contain `/`.
    pub fn payload<H, A>(self, text: impl Into<String>, payload: impl Into<String>, handler: H) -> Self
    where
        H: Handler<CallbackQuery, A>,
        A: 'static,
    {
        self.handler(text.into(), Some(payload.into()), handler)
    }

    fn handler<H, A>(mut self, text: String, payload: Option<String>, handler: H) -> Self
    where
        H: Handler<CallbackQuery, A>,
        A: 'static,
    {
        let handler: Endpoint = Arc::new(move |ctx: UpdateContext| handler.call(ctx));
        self.node_mut().entries.push(Entry::Handler { text, payload, handler });
        self
    }

    /// Adds a button the menu shows but doesn't handle, such as a link or a mini app. The press of one with callback
    /// data goes to the bot's own handlers.
    pub fn extra(mut self, button: InlineKeyboardButton) -> Self {
        self.node_mut().entries.push(Entry::Extra(button));
        self
    }

    /// Starts a new row for the next buttons, as [`InlineKeyboardMarkup::row`] does.
    pub fn row(mut self) -> Self {
        self.node_mut().entries.push(Entry::Row);
        self
    }

    /// Adds a button that opens `child`, a page of its own. The child's id has to be unique in the tree. Its
    /// [`fingerprint`](Self::fingerprint) and [`auto_answer`](Self::auto_answer) settings apply to this whole tree.
    pub fn submenu(mut self, text: impl Into<String>, mut child: Menu) -> Self {
        child.adopt(&self.node.root, &self.state);
        child.node_mut().parent = Some(self.node.id.clone());
        self.node_mut().entries.push(Entry::Submenu { text: text.into(), child });
        self
    }

    /// Adds a button that goes back to this page's parent, one page per press. A root has no parent, so a menu whose
    /// root has one is refused when it is installed.
    pub fn back(mut self, text: impl Into<String>) -> Self {
        self.node_mut().entries.push(Entry::Back { text: text.into() });
        self
    }

    /// Makes every button of this tree carry a stamp of its page, 5 bytes of its callback data, so a button sent by an
    /// older version of the page shows the page as it is now instead of running a handler. Off by default. Changing a
    /// page's text or a button's label changes the stamp; changing what is in a rich page text
    /// ([`MessageText::Rich`]) doesn't.
    ///
    /// The setting is for the whole tree: a page that turns it on keeps it on for the tree it is added to.
    pub fn fingerprint(self) -> Self {
        self.state.fingerprint.store(true, Ordering::Relaxed);
        self
    }

    /// Sets whether the menu answers the press of a handler button before its handler runs; `true` by default. With
    /// `false`, the handler has to answer it, with [`CallbackQuery::answer`]. The menu always answers the presses that
    /// have no handler.
    ///
    /// The setting is for the whole tree: a page that turns it off keeps it off for the tree it is added to.
    pub fn auto_answer(self, enabled: bool) -> Self {
        self.state.auto_answer.store(enabled, Ordering::Relaxed);
        self
    }

    /// This page as a keyboard, to send with `reply_markup`. Fails until the root is installed with
    /// [`Menus`](super::Menus), since nothing would handle its buttons.
    pub fn keyboard(&self) -> Result<InlineKeyboardMarkup> {
        if !self.state.installed.load(Ordering::Relaxed) {
            return Err(Error::InvalidArgument(
                "this menu isn't installed: call client.plugin(Menus::new(menu.clone())) with its root first",
            ));
        }
        self.render()
    }

    /// The text of this page, if one was set.
    pub fn page_text(&self) -> Option<&MessageText> {
        self.node.text.as_ref()
    }

    /// This page's id.
    pub fn id(&self) -> &str {
        &self.node.id
    }

    pub(super) fn mark_installed(&self) {
        self.state.installed.store(true, Ordering::Relaxed);
    }

    pub(super) fn auto_answers(&self) -> bool {
        self.state.auto_answer.load(Ordering::Relaxed)
    }

    fn node_mut(&mut self) -> &mut Node {
        Arc::make_mut(&mut self.node)
    }

    /// Moves this page and those below it into the tree of `root`, which `state` belongs to.
    fn adopt(&mut self, root: &str, state: &Arc<State>) {
        if self.state.fingerprint.load(Ordering::Relaxed) {
            state.fingerprint.store(true, Ordering::Relaxed);
        }
        if !self.state.auto_answer.load(Ordering::Relaxed) {
            state.auto_answer.store(false, Ordering::Relaxed);
        }
        self.state = state.clone();
        let node = self.node_mut();
        node.root = root.to_owned();
        for entry in &mut node.entries {
            if let Entry::Submenu { child, .. } = entry {
                child.adopt(root, state);
            }
        }
    }

    pub(super) fn validate(&self) -> Result<()> {
        if self.node.entries.iter().any(|entry| matches!(entry, Entry::Back { .. })) {
            return Err(Error::other(format!("menu page {:?} is the root and has no parent for `back`", self.node.id)));
        }
        self.validate_page(&mut HashSet::new())
    }

    fn validate_page<'a>(&'a self, pages: &mut HashSet<&'a str>) -> Result<()> {
        let id = self.id();
        if id.contains('/') {
            return Err(Error::other(format!(
                "menu page id {id:?} contains '/', which separates the fields of a button's data"
            )));
        }
        if !pages.insert(id) {
            return Err(Error::other(format!("menu page id {id:?} appears twice in one menu")));
        }
        self.render()?.validate()?;
        for entry in &self.node.entries {
            if let Entry::Submenu { child, .. } = entry {
                child.validate_page(pages)?;
            }
        }
        Ok(())
    }

    fn render(&self) -> Result<InlineKeyboardMarkup> {
        let mut keyboard = InlineKeyboardMarkup::default();
        let stamp = self.stamp();
        // Extra buttons don't count, so adding one keeps the positions of the others.
        let mut position = 0;
        for entry in &self.node.entries {
            let (text, payload) = match entry {
                Entry::Row => {
                    keyboard = keyboard.row();
                    continue;
                }
                Entry::Extra(button) => {
                    keyboard = keyboard.button(button.clone());
                    continue;
                }
                Entry::Handler { text, payload, .. } => (text, payload.as_deref()),
                Entry::Submenu { text, .. } | Entry::Back { text } => (text, None),
            };
            keyboard = keyboard.callback(text.as_str(), self.button_data(text, position, stamp, payload)?);
            position += 1;
        }
        Ok(keyboard)
    }

    fn button_data(&self, label: &str, position: usize, stamp: Option<u16>, payload: Option<&str>) -> Result<String> {
        let mut data = format!("{PREFIX}{}/{}/{position}", self.node.root, self.node.id);
        if let Some(stamp) = stamp {
            data.push_str(&format!("-{stamp:04x}"));
        }
        if let Some(payload) = payload {
            data.push('/');
            data.push_str(payload);
        }
        if data.len() > 64 {
            return Err(Error::other(format!(
                "menu page {:?} button {label:?}: callback data is {} bytes, the limit is 64; shorten the page ids or \
                 the payload",
                self.node.id,
                data.len()
            )));
        }
        Ok(data)
    }

    /// What the data of every button of this tree starts with, and that of no other menu.
    pub(super) fn prefix(&self) -> String {
        format!("{PREFIX}{}/", self.node.root)
    }

    /// What a press with `data` does, which starts with [`prefix`](Self::prefix). An error when it names a page the
    /// menu doesn't have. The data can be made up, so anything else that doesn't fit only shows the page.
    pub(super) fn resolve(&self, data: &str) -> Result<Resolved> {
        let root = &self.node.root;
        let rest = data.get(PREFIX.len() + root.len() + 1..).unwrap_or_default();
        let (page_id, button) = rest.split_once('/').unwrap_or((rest, ""));
        let Some(page) = self.find(page_id) else {
            return Err(Error::other(format!("menu {root:?} has no page {page_id:?}")));
        };
        let (position, payload) = match button.split_once('/') {
            Some((position, payload)) => (position, Some(payload)),
            None => (button, None),
        };
        let (position, stamp) = match position.split_once('-') {
            Some((position, stamp)) => (position, u16::from_str_radix(stamp, 16).ok()),
            None => (position, None),
        };
        let pressed = position.parse::<usize>().ok().filter(|_| stamp == page.stamp()).and_then(|position| {
            page.node.entries.iter().filter(|e| !matches!(e, Entry::Row | Entry::Extra(_))).nth(position)
        });
        Ok(match pressed {
            Some(Entry::Handler { payload: own, handler, .. }) if own.as_deref() == payload => Resolved::Handler {
                page: page.clone(),
                payload: own.clone().unwrap_or_default(),
                handler: handler.clone(),
            },
            Some(Entry::Submenu { child, .. }) => Resolved::Show(child.clone()),
            Some(Entry::Back { .. }) => {
                let parent = page.node.parent.as_deref().and_then(|parent| self.find(parent));
                Resolved::Show(parent.unwrap_or(page).clone())
            }
            _ => Resolved::Show(page.clone()),
        })
    }

    fn find(&self, id: &str) -> Option<&Menu> {
        if self.node.id == id {
            return Some(self);
        }
        self.node.entries.iter().find_map(|entry| match entry {
            Entry::Submenu { child, .. } => child.find(id),
            _ => None,
        })
    }

    /// The stamp this page's buttons carry, when the tree has [`fingerprint`](Self::fingerprint) on.
    fn stamp(&self) -> Option<u16> {
        self.state.fingerprint.load(Ordering::Relaxed).then(|| self.node.stamp())
    }
}

impl fmt::Debug for Menu {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Menu").field("id", &self.node.id).finish_non_exhaustive()
    }
}

impl Node {
    /// A hash of what the page shows, FNV-1a folded to 16 bits: the same in every build, unlike the standard hasher.
    fn stamp(&self) -> u16 {
        let mut hash = 0x811c_9dc5;
        mix(&mut hash, &self.id);
        match &self.text {
            Some(MessageText::Text(text)) => mix(&mut hash, &text.to_html()),
            Some(MessageText::Rich(_)) => mix(&mut hash, "rich"),
            None => {}
        }
        for entry in &self.entries {
            match entry {
                Entry::Row => mix(&mut hash, "|"),
                Entry::Handler { text, payload, .. } => {
                    mix(&mut hash, text);
                    // The payload itself is in the button's data, where a press is checked against it.
                    if payload.is_some() {
                        mix(&mut hash, "?");
                    }
                }
                Entry::Submenu { text, child } => {
                    mix(&mut hash, text);
                    mix(&mut hash, child.id());
                }
                Entry::Back { text } => mix(&mut hash, text),
                Entry::Extra(button) => {
                    mix(&mut hash, &button.text);
                    if let InlineAction::Callback(data) | InlineAction::CallbackWithPassword(data) = &button.action {
                        mix(&mut hash, data);
                    }
                }
            }
        }
        (hash ^ (hash >> 16)) as u16
    }
}

fn mix(hash: &mut u32, text: &str) {
    for byte in text.bytes() {
        *hash = (*hash ^ u32::from(byte)).wrapping_mul(0x0100_0193);
    }
}
