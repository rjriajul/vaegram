use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::PeerRef;

impl Client {
    /// Marks a chat's stories up to and including `max_id` as read.
    ///
    /// Returns the ids that were marked.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.read_stories("me", 10).await?;
    /// # Ok(()) }
    /// ```
    pub async fn read_stories(&self, chat_id: impl Into<PeerRef>, max_id: i32) -> Result<Vec<i32>> {
        let peer = self.resolve_peer(chat_id).await?;
        self.invoke(&functions::stories::ReadStories { peer, max_id }).await
    }
}
