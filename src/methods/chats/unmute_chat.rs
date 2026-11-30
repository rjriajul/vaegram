use crate::Client;
use crate::errors::Result;
use crate::types::PeerRef;

impl Client {
    /// Turns notifications for a chat back on.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.unmute_chat("me").await?;
    /// # Ok(()) }
    /// ```
    pub async fn unmute_chat(&self, chat_id: impl Into<PeerRef>) -> Result<()> {
        self.update_chat_notifications(chat_id).mute_until(0).await
    }
}
