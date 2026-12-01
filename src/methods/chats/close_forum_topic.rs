use crate::Client;
use crate::errors::Result;
use crate::types::PeerRef;

impl Client {
    /// Closes a forum topic so only admins can post in it.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.close_forum_topic("me", 10).await?;
    /// # Ok(()) }
    /// ```
    pub async fn close_forum_topic(&self, chat_id: impl Into<PeerRef>, topic_id: i32) -> Result<()> {
        self.edit_forum_topic(chat_id, topic_id).closed(true).await
    }
}
