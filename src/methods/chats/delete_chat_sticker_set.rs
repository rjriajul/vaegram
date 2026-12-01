use crate::Client;
use crate::errors::Result;
use crate::raw::base;
use crate::types::PeerRef;

impl Client {
    /// Removes the group sticker set from a supergroup.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.delete_chat_sticker_set("me").await?;
    /// # Ok(()) }
    /// ```
    pub async fn delete_chat_sticker_set(&self, chat_id: impl Into<PeerRef>) -> Result<()> {
        self.set_chat_stickers(&chat_id.into(), base::InputStickerSet::InputStickerSetEmpty).await
    }
}
