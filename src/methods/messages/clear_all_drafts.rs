use crate::Client;
use crate::errors::Result;
use crate::raw::functions;

impl Client {
    /// Deletes the account's drafts in every chat.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.clear_all_drafts().await?;
    /// # Ok(()) }
    /// ```
    pub async fn clear_all_drafts(&self) -> Result<()> {
        self.invoke(&functions::messages::ClearAllDrafts {}).await?;
        Ok(())
    }
}
