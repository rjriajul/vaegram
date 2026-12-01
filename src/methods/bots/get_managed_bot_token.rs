use crate::Client;
use crate::errors::Result;
use crate::raw::{base, functions};
use crate::types::PeerRef;

impl Client {
    /// Returns the current token of a bot you manage without revoking it.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_managed_bot_token(123456789).await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_managed_bot_token(&self, bot_id: impl Into<PeerRef>) -> Result<String> {
        let bot = self.resolve_user(&bot_id.into()).await?;
        let base::bots::ExportedBotToken::ExportedBotToken(t) =
            self.invoke(&functions::bots::ExportBotToken { bot, revoke: false }).await?;
        Ok(t.token)
    }
}
