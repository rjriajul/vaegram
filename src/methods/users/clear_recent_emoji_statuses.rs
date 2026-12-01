use crate::Client;
use crate::errors::Result;
use crate::raw::functions;

impl Client {
    /// Clears the list of recently used emoji statuses.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.clear_recent_emoji_statuses().await?;
    /// # Ok(()) }
    /// ```
    pub async fn clear_recent_emoji_statuses(&self) -> Result<()> {
        self.invoke(&functions::account::ClearRecentEmojiStatuses {}).await?;
        Ok(())
    }
}
