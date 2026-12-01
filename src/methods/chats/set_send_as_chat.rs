use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::PeerRef;

impl Client {
    /// Sets the chat you send as by default in a chat. See [`Client::get_send_as_chats`].
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.set_send_as_chat("me", -1001234567890).await?;
    /// # Ok(()) }
    /// ```
    pub async fn set_send_as_chat(
        &self,
        chat_id: impl Into<PeerRef>,
        send_as_chat_id: impl Into<PeerRef>,
    ) -> Result<()> {
        let peer = self.resolve_peer(chat_id).await?;
        let send_as = self.resolve_peer(send_as_chat_id).await?;
        self.invoke(&functions::messages::SaveDefaultSendAs { peer, send_as }).await?;
        Ok(())
    }
}
