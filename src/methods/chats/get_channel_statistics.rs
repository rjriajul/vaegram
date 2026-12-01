use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::{ChannelStatistics, PeerRef};

impl Client {
    /// Returns the statistics Telegram keeps for a broadcast channel.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_channel_statistics("me").await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_channel_statistics(&self, chat_id: impl Into<PeerRef>) -> Result<ChannelStatistics> {
        let channel = self.resolve_channel(&chat_id.into()).await?;
        let stats = self.invoke(&functions::stats::GetBroadcastStats { dark: false, channel }).await?;
        Ok(ChannelStatistics::parse(stats))
    }
}
