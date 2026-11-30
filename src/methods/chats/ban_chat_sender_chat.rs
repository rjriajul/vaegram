use crate::Client;
use crate::errors::Result;
use crate::types::PeerRef;

impl Client {
    /// Bans a channel from sending messages in a chat as itself.
    ///
    /// Same as [`Client::ban_chat_member`] with no expiry.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.ban_chat_sender_chat("me", 123456789).await?;
    /// # Ok(()) }
    /// ```
    pub async fn ban_chat_sender_chat(
        &self,
        chat_id: impl Into<PeerRef>,
        sender_chat_id: impl Into<PeerRef>,
    ) -> Result<()> {
        self.ban_chat_member(chat_id, sender_chat_id).await
    }
}
