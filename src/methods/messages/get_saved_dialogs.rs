use crate::Client;
use crate::errors::Result;
use crate::methods::pages::DialogPages;
use crate::raw::functions;
use crate::types::SavedDialog;

/// The dialogs of Saved Messages. Awaiting it collects the dialogs into a `Vec`, up to
/// [`limit`](GetSavedDialogs::limit); [`next`](GetSavedDialogs::next) reads them one at a time.
#[must_use = "a pager does nothing until it is awaited or read with next()"]
pub struct GetSavedDialogs<'a> {
    client: &'a Client,
    pages: DialogPages<SavedDialog>,
}

impl Client {
    /// Lists the dialogs Saved Messages is split into, one per original chat or sender.
    ///
    /// Awaiting the pager collects every dialog into a `Vec<SavedDialog>`.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_saved_dialogs().await?;
    /// # Ok(()) }
    /// ```
    pub fn get_saved_dialogs(&self) -> GetSavedDialogs<'_> {
        GetSavedDialogs { client: self, pages: DialogPages::new() }
    }
}

impl GetSavedDialogs<'_> {
    /// Stops after this many dialogs.
    /// Without it the walk runs to the last dialog.
    pub fn limit(mut self, limit: usize) -> Self {
        self.pages.remaining = limit;
        self
    }

    /// Returns the next dialog, fetching a page when the buffered one is used up. `None` after the last.
    pub async fn next(&mut self) -> Result<Option<SavedDialog>> {
        loop {
            if let Some(dialog) = self.pages.pop() {
                return Ok(Some(dialog));
            }
            let Some(limit) = self.pages.limit() else { return Ok(None) };
            let request = functions::messages::GetSavedDialogs {
                exclude_pinned: false,
                parent_peer: None,
                offset_date: self.pages.offset_date,
                offset_id: self.pages.offset_id,
                offset_peer: self.pages.offset_peer.clone(),
                limit,
                hash: 0,
            };
            let (dialogs, count, next) = SavedDialog::unpack(self.client, self.client.invoke(&request).await?);
            self.pages.refill(self.client, dialogs, count < limit as usize, next).await?;
        }
    }
}

pager!(GetSavedDialogs, SavedDialog);
