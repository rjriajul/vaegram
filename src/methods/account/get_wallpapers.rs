use crate::Client;
use crate::errors::Result;
use crate::raw::{base, functions};
use crate::types::ChatBackground;

impl Client {
    /// Returns the wallpapers saved to the account.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_wallpapers().await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_wallpapers(&self) -> Result<Vec<ChatBackground>> {
        match self.invoke(&functions::account::GetWallPapers { hash: 0 }).await? {
            base::account::WallPapers::WallPapers(w) => {
                Ok(w.wallpapers.into_iter().map(ChatBackground::parse).collect())
            }
            base::account::WallPapers::WallPapersNotModified => Ok(Vec::new()),
        }
    }
}
