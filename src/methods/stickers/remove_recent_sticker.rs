use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::Sticker;

impl Client {
    /// Removes a sticker from the account's recent stickers.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client, sticker: &vaegram::types::Sticker) -> vaegram::Result<()> {
    /// client.remove_recent_sticker(sticker).await?;
    /// # Ok(()) }
    /// ```
    pub async fn remove_recent_sticker(&self, sticker: &Sticker) -> Result<()> {
        let id = sticker.input_document();
        let request = functions::messages::SaveRecentSticker { attached: false, id, unsave: true };
        self.invoke(&request).await?;
        Ok(())
    }
}
