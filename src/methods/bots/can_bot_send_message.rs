use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::PeerRef;

impl Client {
    /// Returns whether the bot is allowed to message you.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.can_bot_send_message(123456789).await?;
    /// # Ok(()) }
    /// ```
    pub async fn can_bot_send_message(&self, bot_id: impl Into<PeerRef>) -> Result<bool> {
        self.invoke(&functions::bots::CanSendMessage { bot: self.resolve_user(&bot_id.into()).await? }).await
    }
}
