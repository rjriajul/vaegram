use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::PeerRef;

impl Client {
    /// Shows a forum as one message list instead of separate topics, for you only.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.toggle_view_forum_as_messages("me", true).await?;
    /// # Ok(()) }
    /// ```
    pub async fn toggle_view_forum_as_messages(&self, chat_id: impl Into<PeerRef>, enabled: bool) -> Result<()> {
        let channel = self.resolve_channel(&chat_id.into()).await?;
        self.invoke(&functions::channels::ToggleViewForumAsMessages { channel, enabled }).await?;
        Ok(())
    }
}
