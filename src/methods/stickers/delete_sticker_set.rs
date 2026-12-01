use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::utils::input_sticker_set;

impl Client {
    /// Deletes the sticker set with this short `name` for everyone.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.delete_sticker_set("cats_by_bot").await?;
    /// # Ok(()) }
    /// ```
    pub async fn delete_sticker_set(&self, name: &str) -> Result<()> {
        self.invoke(&functions::stickers::DeleteStickerSet { stickerset: input_sticker_set(name) }).await?;
        Ok(())
    }
}
