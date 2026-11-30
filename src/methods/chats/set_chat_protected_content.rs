use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::PeerRef;

impl Client {
    /// Turns protected content on or off, which blocks forwarding and saving of the chat's messages.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.set_chat_protected_content("me", true).await?;
    /// # Ok(()) }
    /// ```
    pub async fn set_chat_protected_content(&self, chat_id: impl Into<PeerRef>, enabled: bool) -> Result<()> {
        let peer = self.resolve_peer(chat_id).await?;
        self.invoke(&functions::messages::ToggleNoForwards { peer, enabled, request_msg_id: None }).await?;
        Ok(())
    }
}
