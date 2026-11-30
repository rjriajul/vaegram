use crate::Client;
use crate::errors::Result;
use crate::types::PeerRef;

impl Client {
    /// Removes the verification your organization gave to a chat.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.remove_chat_verification("me").await?;
    /// # Ok(()) }
    /// ```
    pub async fn remove_chat_verification(&self, chat_id: impl Into<PeerRef>) -> Result<()> {
        self.set_custom_verification(chat_id.into(), false, None).await
    }
}
