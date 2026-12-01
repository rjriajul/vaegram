use super::edit_forum_topic::GENERAL_TOPIC_ID;

use crate::Client;
use crate::errors::Result;
use crate::types::PeerRef;

impl Client {
    /// Hides the General topic of a forum; Telegram also closes it if it was open.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.hide_general_forum_topic("me").await?;
    /// # Ok(()) }
    /// ```
    pub async fn hide_general_forum_topic(&self, chat_id: impl Into<PeerRef>) -> Result<()> {
        self.edit_forum_topic(chat_id, GENERAL_TOPIC_ID).hidden(true).await
    }
}
