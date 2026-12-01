use crate::Client;
use crate::errors::Result;
use crate::raw::{base, functions};
use crate::types::PremiumPromo;

impl Client {
    /// Returns Telegram's Premium status text and the subscription periods on offer.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_premium_promo().await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_premium_promo(&self) -> Result<PremiumPromo> {
        let base::help::PremiumPromo::PremiumPromo(promo) = self.invoke(&functions::help::GetPremiumPromo {}).await?;
        Ok(PremiumPromo::parse(*promo))
    }
}
