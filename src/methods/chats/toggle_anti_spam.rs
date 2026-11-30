use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::PeerRef;

impl Client {
    /// Turns Telegram's anti-spam filter on or off for a supergroup.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.toggle_anti_spam("me", true).await?;
    /// # Ok(()) }
    /// ```
    pub async fn toggle_anti_spam(&self, chat_id: impl Into<PeerRef>, enabled: bool) -> Result<()> {
        let channel = self.resolve_channel(&chat_id.into()).await?;
        self.invoke(&functions::channels::ToggleAntiSpam { channel, enabled }).await?;
        Ok(())
    }
}
