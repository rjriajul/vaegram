use crate::Client;
use crate::errors::Result;
use crate::types::PeerRef;

impl Client {
    /// Unpins a chat from the top of your chat list.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.unpin_chat("me").await?;
    /// # Ok(()) }
    /// ```
    pub async fn unpin_chat(&self, chat_id: impl Into<PeerRef>) -> Result<()> {
        self.toggle_dialog_pin(chat_id, false).await
    }
}
