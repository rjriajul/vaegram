use crate::Client;
use crate::errors::Result;
use crate::types::{Message, PeerRef};

use super::get_saved_history::GetSavedHistory;

/// Messages of one topic of a direct messages chat, newest first. Awaiting it collects the messages into a `Vec`, up to
/// [`limit`](GetDirectMessagesChatTopicHistory::limit); [`next`](GetDirectMessagesChatTopicHistory::next) reads them
/// one at a time.
///
/// Set `limit` before awaiting; without it this reads the whole topic (one request per 100 messages).
#[must_use = "a pager does nothing until it is awaited or read with next()"]
pub struct GetDirectMessagesChatTopicHistory<'a>(GetSavedHistory<'a>);

impl Client {
    /// Walks the messages of one topic of the direct messages chat `chat_id`, newest first.
    ///
    /// `topic_id` is the id of the user writing to the chat.
    ///
    /// Awaiting the pager collects every message into a `Vec<Message>`.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_direct_messages_chat_topic_history("me", 123456789).await?;
    /// # Ok(()) }
    /// ```
    pub fn get_direct_messages_chat_topic_history(
        &self,
        chat_id: impl Into<PeerRef>,
        topic_id: i64,
    ) -> GetDirectMessagesChatTopicHistory<'_> {
        GetDirectMessagesChatTopicHistory(GetSavedHistory::of_topic(self, chat_id.into(), PeerRef::Id(topic_id)))
    }
}

impl GetDirectMessagesChatTopicHistory<'_> {
    /// Stops after this many messages.
    /// The default reads the whole topic.
    pub fn limit(mut self, limit: usize) -> Self {
        self.0 = self.0.limit(limit);
        self
    }

    /// Starts below this message id, so the walk skips it and anything newer.
    /// Defaults to 0, which starts at the newest message.
    pub fn offset_id(mut self, message_id: i32) -> Self {
        self.0 = self.0.offset_id(message_id);
        self
    }

    /// Starts at messages older than this Unix time.
    /// Defaults to 0, which starts at the newest message.
    pub fn offset_date(mut self, date: i32) -> Self {
        self.0 = self.0.offset_date(date);
        self
    }

    /// Only messages with an id of at least this one.
    /// Defaults to 0, which applies no lower bound.
    pub fn min_id(mut self, message_id: i32) -> Self {
        self.0 = self.0.min_id(message_id);
        self
    }

    /// Only messages with an id of at most this one.
    /// Defaults to 0, which applies no upper bound.
    pub fn max_id(mut self, message_id: i32) -> Self {
        self.0 = self.0.max_id(message_id);
        self
    }

    /// Returns the next message, or `None` at the end of the topic.
    pub async fn next(&mut self) -> Result<Option<Message>> {
        self.0.next().await
    }
}

pager!(GetDirectMessagesChatTopicHistory, Message);

#[cfg(test)]
mod tests {
    use crate::Client;
    use crate::raw::{Serializable, base, functions, types};

    fn user(id: i64) -> base::InputPeer {
        base::InputPeer::InputPeerUser(Box::new(types::InputPeerUser { user_id: id, access_hash: 1 }))
    }

    #[tokio::test]
    async fn topic_history_sends_parent_and_topic() {
        let (client, mut rx) = Client::recording_raw();
        for id in [9, 5] {
            client.0.peers.lock().unwrap().insert(id, user(id));
        }
        let _ = client.get_direct_messages_chat_topic_history(9_i64, 5).limit(3).min_id(2).max_id(40).next().await;
        let expected = functions::messages::GetSavedHistory {
            parent_peer: Some(user(9)),
            peer: user(5),
            offset_id: 0,
            offset_date: 0,
            add_offset: 0,
            limit: 3,
            max_id: 40,
            min_id: 2,
            hash: 0,
        };
        assert_eq!(rx.try_recv().unwrap(), expected.to_bytes());
    }
}
