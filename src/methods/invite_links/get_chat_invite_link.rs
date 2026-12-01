use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::{ChatInviteLink, PeerRef};

impl Client {
    /// Returns one invite link of the chat with its usage details.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_chat_invite_link("me", "https://t.me/+abcdefghij").await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_chat_invite_link(
        &self,
        chat_id: impl Into<PeerRef>,
        invite_link: impl Into<String>,
    ) -> Result<ChatInviteLink> {
        let request = functions::messages::GetExportedChatInvite {
            peer: self.resolve_peer(chat_id).await?,
            link: invite_link.into(),
        };
        ChatInviteLink::parse_edited(self, self.invoke(&request).await?)
    }
}
