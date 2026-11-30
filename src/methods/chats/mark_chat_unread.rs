use crate::Client;
use crate::errors::Result;
use crate::raw::{base, functions, types};
use crate::types::PeerRef;

impl Client {
    /// Flags a chat as unread, without changing which messages are read.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.mark_chat_unread("me").await?;
    /// # Ok(()) }
    /// ```
    pub async fn mark_chat_unread(&self, chat_id: impl Into<PeerRef>) -> Result<()> {
        let peer = types::InputDialogPeer { peer: self.resolve_peer(chat_id).await? };
        let peer = base::InputDialogPeer::InputDialogPeer(Box::new(peer));
        self.invoke(&functions::messages::MarkDialogUnread { unread: true, parent_peer: None, peer }).await?;
        Ok(())
    }
}
