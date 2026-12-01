use crate::Client;
use crate::errors::Result;
use crate::methods::accepted;
use crate::raw::functions;
use crate::types::ChatBackground;

impl Client {
    /// Installs a wallpaper with its display settings.
    ///
    /// ```no_run
    /// # async fn f(
    /// #     client: &vaegram::Client,
    /// #     wallpaper: &vaegram::types::ChatBackground,
    /// # ) -> vaegram::Result<()> {
    /// client.install_wallpaper(wallpaper).await?;
    /// # Ok(()) }
    /// ```
    pub async fn install_wallpaper(&self, wallpaper: &ChatBackground) -> Result<()> {
        let (settings, wallpaper) = (wallpaper.write_settings(), wallpaper.write());
        accepted(self.invoke(&functions::account::InstallWallPaper { wallpaper, settings }).await?)
    }
}
