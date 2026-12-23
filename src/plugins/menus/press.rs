use std::fmt;
use std::sync::Arc;

use super::Menu;
use crate::errors::Result;
use crate::types::CallbackQuery;

/// The press of a handler button of an installed [`Menu`], which its handler takes as a `Dep<MenuPress>`: the page
/// the button is on, its payload, and the query behind the press.
#[derive(Clone)]
pub struct MenuPress {
    menu: Menu,
    payload: String,
    // Shared: every handler that takes the press gets a clone.
    query: Arc<CallbackQuery>,
}

impl MenuPress {
    pub(super) fn new(menu: Menu, payload: String, query: CallbackQuery) -> Self {
        MenuPress { menu, payload, query: Arc::new(query) }
    }

    /// The page the press is on, to render its keyboard or read its text.
    pub fn menu(&self) -> &Menu {
        &self.menu
    }

    /// The id of the page the press is on.
    pub fn page(&self) -> &str {
        self.menu.id()
    }

    /// The payload of the pressed button, empty when it has none. It is always one the menu was built with, never
    /// made up by whoever sent the press.
    pub fn payload(&self) -> &str {
        &self.payload
    }

    /// The query that pressed the button, to answer it or read its message.
    pub fn query(&self) -> &CallbackQuery {
        &self.query
    }

    /// Edits the pressed message to this page. With a page text, the text and keyboard change in one request; without
    /// one, only the keyboard changes and the message keeps its text. A message that already shows the page is fine.
    pub async fn refresh(&self) -> Result<()> {
        show(&self.menu, &self.query).await
    }
}

/// Edits the message `query` is about to the page `menu`, for [`MenuPress::refresh`].
pub(super) async fn show(menu: &Menu, query: &CallbackQuery) -> Result<()> {
    let keyboard = menu.keyboard()?;
    let edited = match menu.page_text() {
        Some(text) => query.edit_message_text(text.clone()).reply_markup(keyboard).await,
        None => query.edit_message_reply_markup(Some(keyboard)).await,
    };
    match edited {
        // The page is already there, as after a double tap.
        Err(error) if error.is_message_not_modified() => Ok(()),
        edited => edited,
    }
}

impl fmt::Debug for MenuPress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MenuPress").field("page", &self.page()).field("payload", &self.payload).finish_non_exhaustive()
    }
}
