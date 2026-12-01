use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::EmojiStatus;

impl Client {
    /// Returns the collectible emoji statuses available to set.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_collectible_emoji_statuses().await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_collectible_emoji_statuses(&self) -> Result<Vec<EmojiStatus>> {
        Ok(EmojiStatus::parse_list(self.invoke(&functions::account::GetCollectibleEmojiStatuses { hash: 0 }).await?))
    }
}
