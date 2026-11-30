use crate::Client;
use crate::errors::Result;
use crate::raw::functions;

impl Client {
    /// Forgets the cards providers saved for this account.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.delete_saved_credentials().await?;
    /// # Ok(()) }
    /// ```
    pub async fn delete_saved_credentials(&self) -> Result<()> {
        self.invoke(&functions::payments::ClearSavedInfo { credentials: true, info: false }).await?;
        Ok(())
    }
}
