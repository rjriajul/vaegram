use crate::Client;
use crate::errors::Result;
use crate::raw::functions;

impl Client {
    /// Empties the account's recent stickers.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.clear_recent_stickers().await?;
    /// # Ok(()) }
    /// ```
    pub async fn clear_recent_stickers(&self) -> Result<()> {
        self.invoke(&functions::messages::ClearRecentStickers { attached: false }).await?;
        Ok(())
    }
}
