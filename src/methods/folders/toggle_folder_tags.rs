use crate::Client;
use crate::errors::Result;
use crate::raw::functions;

impl Client {
    /// Turns folder tags in the chat list on or off for the account.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.toggle_folder_tags(true).await?;
    /// # Ok(()) }
    /// ```
    pub async fn toggle_folder_tags(&self, enabled: bool) -> Result<()> {
        self.invoke(&functions::messages::ToggleDialogFilterTags { enabled }).await?;
        Ok(())
    }
}
