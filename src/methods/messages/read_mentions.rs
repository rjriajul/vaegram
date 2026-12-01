use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::PeerRef;

impl Client {
    /// Marks all unread mentions in a chat as read.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.read_mentions("me").await?;
    /// # Ok(()) }
    /// ```
    pub async fn read_mentions(&self, chat_id: impl Into<PeerRef>) -> Result<()> {
        let (chat_id, peer) = self.resolve(&chat_id.into()).await?;
        self.affected_history(chat_id, &functions::messages::ReadMentions { peer, top_msg_id: None }).await
    }
}
