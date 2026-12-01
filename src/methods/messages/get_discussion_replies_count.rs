use super::pages::count;
use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::PeerRef;

impl Client {
    /// Returns how many replies `message_id` has.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_discussion_replies_count("me", 10).await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_discussion_replies_count(&self, chat_id: impl Into<PeerRef>, message_id: i32) -> Result<i32> {
        let request = functions::messages::GetReplies {
            peer: self.resolve_peer(chat_id).await?,
            msg_id: message_id,
            offset_id: 0,
            offset_date: 0,
            add_offset: 0,
            limit: 1,
            max_id: 0,
            min_id: 0,
            hash: 0,
        };
        Ok(count(&self.invoke(&request).await?))
    }
}
