use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::PeerRef;

impl Client {
    /// Makes joining a supergroup or channel need admin approval, or turns that off.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.toggle_join_request("me", true).await?;
    /// # Ok(()) }
    /// ```
    pub async fn toggle_join_request(&self, chat_id: impl Into<PeerRef>, enabled: bool) -> Result<()> {
        let channel = self.resolve_channel(&chat_id.into()).await?;
        let request =
            functions::channels::ToggleJoinRequest { apply_to_invites: false, channel, enabled, guard_bot: None };
        self.invoke(&request).await?;
        Ok(())
    }
}
