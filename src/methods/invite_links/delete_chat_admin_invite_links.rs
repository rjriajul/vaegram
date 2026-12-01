use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::PeerRef;

impl Client {
    /// Deletes every revoked link the admin created.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.delete_chat_admin_invite_links("me", 123456789).await?;
    /// # Ok(()) }
    /// ```
    pub async fn delete_chat_admin_invite_links(
        &self,
        chat_id: impl Into<PeerRef>,
        admin_id: impl Into<PeerRef>,
    ) -> Result<()> {
        let request = functions::messages::DeleteRevokedExportedChatInvites {
            peer: self.resolve_peer(chat_id).await?,
            admin_id: self.resolve_user(&admin_id.into()).await?,
        };
        self.invoke(&request).await?;
        Ok(())
    }
}
