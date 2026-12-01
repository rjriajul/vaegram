use super::edit_forum_topic::GENERAL_TOPIC_ID;

use crate::Client;
use crate::errors::Result;
use crate::types::PeerRef;

impl Client {
    /// Renames the General topic of a forum.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.edit_general_forum_topic("me", "Cat Club").await?;
    /// # Ok(()) }
    /// ```
    pub async fn edit_general_forum_topic(&self, chat_id: impl Into<PeerRef>, title: impl Into<String>) -> Result<()> {
        self.edit_forum_topic(chat_id, GENERAL_TOPIC_ID).title(title).await
    }
}
