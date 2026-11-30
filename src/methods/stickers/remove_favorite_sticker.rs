use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::Sticker;

impl Client {
    /// Removes a sticker from the account's favorite stickers.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client, sticker: &vaegram::types::Sticker) -> vaegram::Result<()> {
    /// client.remove_favorite_sticker(sticker).await?;
    /// # Ok(()) }
    /// ```
    pub async fn remove_favorite_sticker(&self, sticker: &Sticker) -> Result<()> {
        self.invoke(&functions::messages::FaveSticker { id: sticker.input_document(), unfave: true }).await?;
        Ok(())
    }
}
