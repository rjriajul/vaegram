use crate::Client;
use crate::dispatcher::Entities;
use crate::errors::Result;
use crate::raw::{base, functions, types};
use crate::types::{Message, PeerRef};
use crate::utils::{CHANNEL_OFFSET, get_peer_id};

impl Client {
    /// Returns messages of a chat by id.
    ///
    /// The result lines up with `message_ids`, one slot per id: missing or service messages are `None`. Compare
    /// [`get_stories`](Client::get_stories), which leaves missing stories out.
    ///
    /// It also looks up what the client's fetch options ask for;
    /// [`get_messages_without_extras`](Client::get_messages_without_extras) skips that.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_messages("me", &[10, 11]).await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_messages(&self, chat_id: impl Into<PeerRef>, message_ids: &[i32]) -> Result<Vec<Option<Message>>> {
        let mut found = self.get_messages_without_extras(chat_id, message_ids).await?;
        self.prefetch_found(&mut found).await;
        Ok(found)
    }

    /// As [`get_messages`](Client::get_messages), but without the lookups the client's fetch options ask for
    /// (`fetch_replies`, `fetch_topics`, `fetch_stories` and `fetch_stickers` of
    /// [`ClientBuilder`](crate::ClientBuilder)): it sends the one request for the messages, and helpers such as
    /// [`reply_to_message`](Message::reply_to_message) ask Telegram when called.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_messages_without_extras("me", &[10, 11]).await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_messages_without_extras(
        &self,
        chat_id: impl Into<PeerRef>,
        message_ids: &[i32],
    ) -> Result<Vec<Option<Message>>> {
        let (found, entities) = self.get_raw_messages(chat_id, message_ids).await?;
        Ok(found.into_iter().map(|m| m.map(|m| Message::parse(self, m, &entities))).collect())
    }

    pub(crate) async fn get_raw_messages(
        &self,
        chat_id: impl Into<PeerRef>,
        message_ids: &[i32],
    ) -> Result<(Vec<Option<Box<types::Message>>>, Entities)> {
        let chat_id = self.peer_id(chat_id.into()).await?;
        let id =
            message_ids.iter().map(|&id| base::InputMessage::InputMessageID(types::InputMessageID { id })).collect();
        let found = if chat_id <= -CHANNEL_OFFSET {
            let channel = self.resolve_channel(&chat_id.into()).await?;
            self.invoke(&functions::channels::GetMessages { channel, id }).await?
        } else {
            self.invoke(&functions::messages::GetMessages { id }).await?
        };
        let (found, entities) = Message::unpack(self, found);
        // Outside channels message ids are per account, so messages.getMessages can return other chats' messages.
        let mut found: Vec<_> = found
            .into_iter()
            .filter_map(|m| match m {
                base::Message::Message(m) if get_peer_id(&m.peer_id) == chat_id => Some(Some(m)),
                _ => None,
            })
            .collect();
        let messages = message_ids
            .iter()
            .enumerate()
            .map(|(i, &id)| {
                let slot = found.iter_mut().find(|m| m.as_ref().is_some_and(|m| m.id == id))?;
                // Telegram sends a message asked for twice once, so its last slot takes it and the others copy it.
                if message_ids[i + 1..].contains(&id) { slot.clone() } else { slot.take() }
            })
            .collect();
        Ok((messages, entities))
    }
}

#[cfg(test)]
mod tests {
    use crate::Client;
    use crate::client::sent;
    use crate::raw::functions::{channels, messages};
    use crate::raw::{Identifiable, Serializable, base, types};
    use crate::types::Message;
    use crate::utils::{get_channel_id, get_peer};

    #[tokio::test]
    async fn an_id_asked_for_twice_fills_both_slots() {
        let message = |id| base::Message::Message(Box::new(Message::bare(id, get_peer(-5), 1)));
        let messages = vec![message(4), message(6)];
        let page = types::messages::Messages { messages, topics: Vec::new(), chats: Vec::new(), users: Vec::new() };
        let page = base::messages::Messages::Messages(Box::new(page)).to_bytes();
        let (client, _sent) = Client::scripted_raw(vec![Ok(page)]);
        let found = client.get_messages(-5, &[4, 6, 5, 4]).await.unwrap();
        let ids: Vec<_> = found.iter().map(|m| m.as_ref().map(|m| m.id)).collect();
        assert_eq!(ids, [Some(4), Some(6), None, Some(4)]);
    }

    #[tokio::test]
    async fn channels_use_channel_methods() {
        let (client, mut rx) = Client::recording_raw();
        let channel = get_channel_id(9);
        let peer = types::InputPeerChannel { channel_id: 9, access_hash: 1 };
        client.0.peers.lock().unwrap().insert(channel, base::InputPeer::InputPeerChannel(Box::new(peer)));
        let rx = &mut rx;

        let ids = (
            sent(rx, client.get_messages(-5, &[1])).await,
            sent(rx, client.get_messages(channel, &[1])).await,
            sent(rx, client.read_chat_history(-5, 0)).await,
            sent(rx, client.read_chat_history(channel, 0)).await,
        );
        let expected = (
            messages::GetMessages::CONSTRUCTOR_ID,
            channels::GetMessages::CONSTRUCTOR_ID,
            messages::ReadHistory::CONSTRUCTOR_ID,
            channels::ReadHistory::CONSTRUCTOR_ID,
        );
        assert_eq!(ids, expected);
    }
}
