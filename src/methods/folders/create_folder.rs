use crate::Client;
use crate::errors::Result;
use crate::types::Folder;

// Ids 0 and 1 are taken by "All chats" and the archive. Gaps left by deleted folders get reused.
const FIRST_ID: i32 = 2;

impl Client {
    /// Creates a folder and returns it with the id it got.
    ///
    /// The id is the lowest free one from 2 up, since 0 and 1 belong to "All chats" and the archive. The `id`
    /// already on `folder` is ignored. Fetches the folder list through [`Client::get_folders`] to find the id.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client, folder: vaegram::types::Folder) -> vaegram::Result<()> {
    /// let _ = client.create_folder(folder).await?;
    /// # Ok(()) }
    /// ```
    pub async fn create_folder(&self, mut folder: Folder) -> Result<Folder> {
        let taken = self.get_folders().await?;
        folder.id = FIRST_ID;
        while taken.iter().any(|f| f.id == folder.id) {
            folder.id += 1;
        }
        self.edit_folder(&folder).await?;
        Ok(folder)
    }
}
