use crate::Client;
use crate::errors::Result;
use crate::types::PeerRef;

impl Client {
    /// Deletes a supergroup for everyone. Same as [`Client::delete_channel`].
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.delete_supergroup("me").await?;
    /// # Ok(()) }
    /// ```
    pub async fn delete_supergroup(&self, chat_id: impl Into<PeerRef>) -> Result<()> {
        self.delete_channel(chat_id).await
    }
}
