use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::{PeerRef, SupergroupStatistics};

impl Client {
    /// Returns the statistics Telegram keeps for a supergroup.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_supergroup_statistics("me").await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_supergroup_statistics(&self, chat_id: impl Into<PeerRef>) -> Result<SupergroupStatistics> {
        let channel = self.resolve_channel(&chat_id.into()).await?;
        let stats = self.invoke(&functions::stats::GetMegagroupStats { dark: false, channel }).await?;
        Ok(SupergroupStatistics::parse(self, stats))
    }
}
