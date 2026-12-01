use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::Folder;

impl Client {
    /// Saves `folder` under its `id`, replacing the folder that has that id.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client, folder: &vaegram::types::Folder) -> vaegram::Result<()> {
    /// client.edit_folder(folder).await?;
    /// # Ok(()) }
    /// ```
    pub async fn edit_folder(&self, folder: &Folder) -> Result<()> {
        let filter = Some(folder.write(self).await?);
        self.invoke(&functions::messages::UpdateDialogFilter { id: folder.id, filter }).await?;
        Ok(())
    }
}
