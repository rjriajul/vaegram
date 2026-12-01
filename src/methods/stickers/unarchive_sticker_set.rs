use crate::Client;
use crate::errors::Result;

impl Client {
    /// Moves an archived sticker set, found by its `name`, back to the installed sets.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.unarchive_sticker_set("cats_by_bot").await?;
    /// # Ok(()) }
    /// ```
    pub async fn unarchive_sticker_set(&self, name: &str) -> Result<()> {
        self.toggle_sticker_set_archived(name, false).await
    }
}
