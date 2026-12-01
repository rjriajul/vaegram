use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::PeerRef;

impl Client {
    /// Refunds a Stars payment made to the bot, found by its payment charge id.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.refund_star_payment(123456789, "charge_id").await?;
    /// # Ok(()) }
    /// ```
    pub async fn refund_star_payment(
        &self,
        user_id: impl Into<PeerRef>,
        telegram_payment_charge_id: &str,
    ) -> Result<()> {
        let request = functions::payments::RefundStarsCharge {
            user_id: self.resolve_user(&user_id.into()).await?,
            charge_id: telegram_payment_charge_id.into(),
        };
        self.invoke(&request).await.map(drop)
    }
}
