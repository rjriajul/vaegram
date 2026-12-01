use crate::Client;
use crate::errors::Result;
use crate::methods::accepted;
use crate::raw::functions;
use crate::types::PeerRef;

impl Client {
    /// Hides the promoted chat returned by [`get_promo_data`](Client::get_promo_data).
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.hide_promo_data("me").await?;
    /// # Ok(()) }
    /// ```
    pub async fn hide_promo_data(&self, chat_id: impl Into<PeerRef>) -> Result<()> {
        let peer = self.resolve_peer(chat_id).await?;
        accepted(self.invoke(&functions::help::HidePromoData { peer }).await?)
    }
}
