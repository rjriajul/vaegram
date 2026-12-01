use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::StickerSet;
use crate::utils::input_sticker_set;

impl Client {
    /// Renames a sticker set, found by its `name`, and returns the updated set.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.set_sticker_set_title("cats_by_bot", "Cat Club").await?;
    /// # Ok(()) }
    /// ```
    pub async fn set_sticker_set_title(&self, name: &str, title: impl Into<String>) -> Result<StickerSet> {
        let (stickerset, title) = (input_sticker_set(name), title.into());
        let request = functions::stickers::RenameStickerSet { stickerset, title };
        StickerSet::parse(self.invoke(&request).await?)
    }
}
