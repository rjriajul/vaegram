use crate::Client;
use crate::errors::Result;
use crate::raw::{base, functions};
use crate::types::StarAmount;

impl Client {
    /// Returns the Star balance of the current account.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_my_star_balance().await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_my_star_balance(&self) -> Result<StarAmount> {
        let request = functions::payments::GetStarsStatus { ton: false, peer: base::InputPeer::InputPeerSelf };
        let base::payments::StarsStatus::StarsStatus(status) = self.invoke(&request).await?;
        Ok(StarAmount::parse(&status.balance))
    }
}
