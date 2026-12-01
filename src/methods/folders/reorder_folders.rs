use crate::Client;
use crate::errors::{Error, Result};
use crate::raw::functions;

impl Client {
    /// Puts the folders in the order of `folder_ids`.
    ///
    /// An empty slice fails with `Error::InvalidArgument`.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.reorder_folders(&[10, 11]).await?;
    /// # Ok(()) }
    /// ```
    pub async fn reorder_folders(&self, folder_ids: &[i32]) -> Result<()> {
        if folder_ids.is_empty() {
            return Err(Error::InvalidArgument("reorder_folders needs at least one folder id"));
        }
        self.invoke(&functions::messages::UpdateDialogFiltersOrder { order: folder_ids.to_vec() }).await?;
        Ok(())
    }
}
