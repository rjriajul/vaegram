use crate::Client;
use crate::errors::Result;
use crate::types::PeerRef;

impl Client {
    /// Unpins a forum topic.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.unpin_forum_topic("me", 10).await?;
    /// # Ok(()) }
    /// ```
    pub async fn unpin_forum_topic(&self, chat_id: impl Into<PeerRef>, topic_id: i32) -> Result<()> {
        self.toggle_forum_topic_pin(chat_id, topic_id, false).await
    }
}
