use crate::Client;
use crate::errors::Result;
use crate::types::PeerRef;

impl Client {
    /// Declines every pending join request of the chat, or only those made through `invite_link`.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.decline_all_chat_join_requests("me", None).await?;
    /// # Ok(()) }
    /// ```
    pub async fn decline_all_chat_join_requests(
        &self,
        chat_id: impl Into<PeerRef>,
        invite_link: Option<&str>,
    ) -> Result<()> {
        self.hide_all_chat_join_requests(chat_id.into(), invite_link, false).await
    }
}
