use crate::Client;
use crate::errors::Result;
use crate::raw::{base, functions};
use crate::types::StickerSet;
use crate::utils::input_sticker_set;

impl Client {
    /// Returns the sets Telegram archived to make room, usually none.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.install_sticker_set("cats_by_bot").await?;
    /// # Ok(()) }
    /// ```
    pub async fn install_sticker_set(&self, name: &str) -> Result<Vec<StickerSet>> {
        let request = functions::messages::InstallStickerSet { stickerset: input_sticker_set(name), archived: false };
        Ok(match self.invoke(&request).await? {
            base::messages::StickerSetInstallResult::StickerSetInstallResultArchive(r) => {
                r.sets.iter().map(StickerSet::parse_covered).collect()
            }
            base::messages::StickerSetInstallResult::StickerSetInstallResultSuccess => Vec::new(),
        })
    }
}
