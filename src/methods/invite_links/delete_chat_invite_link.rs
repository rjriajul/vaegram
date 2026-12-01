use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::PeerRef;

impl Client {
    /// Deletes an invite link of the chat.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.delete_chat_invite_link("me", "https://t.me/+abcdefghij").await?;
    /// # Ok(()) }
    /// ```
    pub async fn delete_chat_invite_link(
        &self,
        chat_id: impl Into<PeerRef>,
        invite_link: impl Into<String>,
    ) -> Result<()> {
        let request = functions::messages::DeleteExportedChatInvite {
            peer: self.resolve_peer(chat_id).await?,
            link: invite_link.into(),
        };
        self.invoke(&request).await?;
        Ok(())
    }
}
