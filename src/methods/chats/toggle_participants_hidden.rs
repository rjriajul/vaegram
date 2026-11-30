use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::PeerRef;

impl Client {
    /// Hides the member list of a supergroup from regular members, or shows it again.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.toggle_participants_hidden("me", true).await?;
    /// # Ok(()) }
    /// ```
    pub async fn toggle_participants_hidden(&self, chat_id: impl Into<PeerRef>, enabled: bool) -> Result<()> {
        let channel = self.resolve_channel(&chat_id.into()).await?;
        self.invoke(&functions::channels::ToggleParticipantsHidden { channel, enabled }).await?;
        Ok(())
    }
}
