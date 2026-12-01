use crate::Client;
use crate::errors::Result;
use crate::raw::functions;

impl Client {
    /// Deletes a folder.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.delete_folder(10).await?;
    /// # Ok(()) }
    /// ```
    pub async fn delete_folder(&self, folder_id: i32) -> Result<()> {
        self.invoke(&functions::messages::UpdateDialogFilter { id: folder_id, filter: None }).await?;
        Ok(())
    }
}
