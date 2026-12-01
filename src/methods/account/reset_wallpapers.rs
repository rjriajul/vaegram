use crate::Client;
use crate::errors::Result;
use crate::methods::accepted;
use crate::raw::functions;

impl Client {
    /// Deletes all installed wallpapers and goes back to the default set.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.reset_wallpapers().await?;
    /// # Ok(()) }
    /// ```
    pub async fn reset_wallpapers(&self) -> Result<()> {
        accepted(self.invoke(&functions::account::ResetWallPapers {}).await?)
    }
}
