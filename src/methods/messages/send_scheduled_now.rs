use crate::Client;
use crate::errors::{Error, Result};
use crate::raw::functions;
use crate::types::{Message, PeerRef};

impl Client {
    /// Sends scheduled messages right away.
    ///
    /// An empty `message_ids` fails with `Error::InvalidArgument`. Returns the messages Telegram reports back.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.send_scheduled_now("me", &[10, 11]).await?;
    /// # Ok(()) }
    /// ```
    pub async fn send_scheduled_now(&self, chat_id: impl Into<PeerRef>, message_ids: &[i32]) -> Result<Vec<Message>> {
        if message_ids.is_empty() {
            return Err(Error::InvalidArgument("send_scheduled_now needs at least one message id"));
        }
        let (chat_id, peer) = self.resolve(&chat_id.into()).await?;
        let request = functions::messages::SendScheduledMessages { peer, id: message_ids.to_vec() };
        let updates = self.invoke_for_chat(chat_id, &request).await?;
        Ok(Message::all_from_updates(self, updates).collect())
    }
}
