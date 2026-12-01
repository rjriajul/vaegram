use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::EmojiStatus;

impl Client {
    /// Returns the emoji statuses you used recently.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_recent_emoji_statuses().await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_recent_emoji_statuses(&self) -> Result<Vec<EmojiStatus>> {
        Ok(EmojiStatus::parse_list(self.invoke(&functions::account::GetRecentEmojiStatuses { hash: 0 }).await?))
    }
}
