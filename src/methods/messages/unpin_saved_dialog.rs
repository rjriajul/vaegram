use crate::Client;
use crate::errors::Result;
use crate::types::PeerRef;

impl Client {
    /// Unpins a saved messages dialog from the top of the list.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.unpin_saved_dialog("me").await?;
    /// # Ok(()) }
    /// ```
    pub async fn unpin_saved_dialog(&self, chat_id: impl Into<PeerRef>) -> Result<()> {
        self.toggle_saved_dialog_pin(chat_id, false).await
    }
}
