use super::edit_forum_topic::GENERAL_TOPIC_ID;

use crate::Client;
use crate::errors::Result;
use crate::types::PeerRef;

impl Client {
    /// Shows the hidden General topic of a forum again.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.unhide_general_forum_topic("me").await?;
    /// # Ok(()) }
    /// ```
    pub async fn unhide_general_forum_topic(&self, chat_id: impl Into<PeerRef>) -> Result<()> {
        self.edit_forum_topic(chat_id, GENERAL_TOPIC_ID).hidden(false).await
    }
}
