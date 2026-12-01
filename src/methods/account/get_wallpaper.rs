use crate::Client;
use crate::errors::Result;
use crate::raw::{base, functions, types};
use crate::types::ChatBackground;

impl Client {
    /// Returns a wallpaper by the slug of its share link.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_wallpaper("cats").await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_wallpaper(&self, slug: impl Into<String>) -> Result<ChatBackground> {
        let slug = types::InputWallPaperSlug { slug: slug.into() };
        let wallpaper = base::InputWallPaper::InputWallPaperSlug(Box::new(slug));
        Ok(ChatBackground::parse(self.invoke(&functions::account::GetWallPaper { wallpaper }).await?))
    }
}
