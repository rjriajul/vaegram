use crate::Client;
use crate::errors::Result;
use crate::raw::functions;

impl Client {
    /// Shows a received gift on the profile again.
    ///
    /// `owned_gift_id` is the `owned_gift_id` of an owned gift, or a unique gift's slug.
    /// [`Client::hide_gift`] undoes it.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.show_gift("owned_gift_id").await?;
    /// # Ok(()) }
    /// ```
    pub async fn show_gift(&self, owned_gift_id: impl Into<String>) -> Result<()> {
        let stargift = self.input_saved_gift(&owned_gift_id.into()).await?;
        self.invoke(&functions::payments::SaveStarGift { unsave: false, stargift }).await?;
        Ok(())
    }
}
