use crate::Client;
use crate::errors::Result;
use crate::raw::{base, functions};
use crate::types::PeerRef;

impl Client {
    /// Returns the Unix time the other side read an outgoing message.
    ///
    /// `None` when Telegram answers `MESSAGE_NOT_READ_YET`.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_message_read_date("me", 10).await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_message_read_date(&self, chat_id: impl Into<PeerRef>, message_id: i32) -> Result<Option<i32>> {
        let request =
            functions::messages::GetOutboxReadDate { peer: self.resolve_peer(chat_id).await?, msg_id: message_id };
        match self.invoke(&request).await {
            Ok(base::OutboxReadDate::OutboxReadDate(read)) => Ok(Some(read.date)),
            Err(e) if e.is("MESSAGE_NOT_READ_YET") => Ok(None),
            Err(e) => Err(e),
        }
    }
}
