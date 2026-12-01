use crate::Client;
use crate::errors::Result;
use crate::raw::{base, functions};
use crate::types::{BoostsStatus, PeerRef};

impl Client {
    /// Returns the boost level of the chat and the boosts needed for the next level.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_boosts_status("me").await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_boosts_status(&self, chat_id: impl Into<PeerRef>) -> Result<BoostsStatus> {
        let peer = self.resolve_peer(chat_id).await?;
        let base::premium::BoostsStatus::BoostsStatus(status) =
            self.invoke(&functions::premium::GetBoostsStatus { peer }).await?;
        Ok(BoostsStatus::parse(*status))
    }
}
