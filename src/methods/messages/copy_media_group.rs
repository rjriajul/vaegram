use std::collections::BTreeMap;

use super::copy_message::{input_entities, input_media};
use super::send_options::{SendOptions, caption_setters, send_builder};
use crate::Client;
use crate::enums::ParseMode;
use crate::errors::{Error, Result};
use crate::raw::{base, functions, types};
use crate::types::{Message, PeerRef, Text};

#[must_use = "a request does nothing until it is awaited"]
/// Request built by [`Client::copy_media_group`]. Awaiting it returns the new [`Message`]s, sorted by id.
pub struct CopyMediaGroup<'a> {
    client: &'a Client,
    chat_id: PeerRef,
    from_chat_id: PeerRef,
    message_id: i32,
    captions: BTreeMap<usize, Text>,
    parse_mode: Option<ParseMode>,
    options: SendOptions,
    // Why awaiting fails before anything is sent, when the album can't be fetched at all.
    refused: Option<&'static str>,
}

impl Client {
    /// Copies the whole album that `message_id` belongs to, without a link to the original.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.copy_media_group("me", -1001234567890, 10).await?;
    /// # Ok(()) }
    /// ```
    pub fn copy_media_group(
        &self,
        chat_id: impl Into<PeerRef>,
        from_chat_id: impl Into<PeerRef>,
        message_id: i32,
    ) -> CopyMediaGroup<'_> {
        CopyMediaGroup {
            client: self,
            chat_id: chat_id.into(),
            from_chat_id: from_chat_id.into(),
            message_id,
            captions: BTreeMap::new(),
            parse_mode: None,
            options: SendOptions::default(),
            refused: None,
        }
    }
}

impl CopyMediaGroup<'_> {
    /// Replaces the caption of the album item at `position`; `""` removes it. Other items keep theirs.
    /// Without it every item keeps its original caption.
    pub fn caption(mut self, position: usize, caption: impl Into<Text>) -> Self {
        self.captions.insert(position, caption.into());
        self
    }

    pub(crate) fn refuse(mut self, reason: &'static str) -> Self {
        self.refused = Some(reason);
        self
    }

    async fn send(mut self) -> Result<Vec<Message>> {
        let client = self.client;
        if let Some(reason) = self.refused {
            return Err(Error::InvalidArgument(reason));
        }
        if self.options.suggested_post_parameters.is_some() {
            return Err(Error::InvalidArgument("an album can't be a suggested post"));
        }
        if self.options.schedule_repeat_period.is_some() {
            return Err(Error::InvalidArgument("an album can't repeat: sendMultiMedia has no repeat period"));
        }
        let (group, _) = client.media_group(self.from_chat_id, self.message_id).await?;
        if self.captions.last_key_value().is_some_and(|(&position, _)| position >= group.len()) {
            return Err(Error::InvalidArgument("the album has no item at this caption position"));
        }
        let invert_media = group.iter().any(|m| m.invert_media);
        let mut multi_media = Vec::with_capacity(group.len());
        for (position, source) in group.into_iter().enumerate() {
            let source = *source;
            let media = source.media.map(input_media).transpose()?.flatten();
            let media = media.ok_or(Error::Unexpected("getMessages returned an album item without media"))?;
            let (message, entities) = match self.captions.remove(&position) {
                Some(caption) => {
                    let (text, entities) = client.write_text(caption, self.parse_mode).await?;
                    (text, (!entities.is_empty()).then_some(entities))
                }
                None => (source.message, input_entities(client, source.entities).await?),
            };
            let random_id = self.options.random_id(position);
            let single = types::InputSingleMedia { media, random_id, message, entities };
            multi_media.push(base::InputSingleMedia::InputSingleMedia(Box::new(single)));
        }
        let (chat_id, peer) = client.resolve(&self.chat_id).await?;
        let options = self.options;
        let request = functions::messages::SendMultiMedia {
            silent: options.disable_notification,
            background: false,
            clear_draft: false,
            noforwards: options.protect_content,
            update_stickersets_order: false,
            invert_media,
            allow_paid_floodskip: options.allow_paid_broadcast,
            reply_to: options.input_reply_to(client, chat_id, options.thread()).await?,
            peer,
            multi_media,
            schedule_date: options.schedule_date,
            send_as: None,
            quick_reply_shortcut: None,
            effect: options.message_effect_id,
            allow_paid_stars: options.paid_message_star_count,
        };
        let updates = client.invoke_to_chat(chat_id, options.allow_paid_broadcast, &request).await?;
        let mut messages: Vec<_> = Message::all_from_updates(client, updates).collect();
        if messages.is_empty() {
            return Err(Error::Unexpected("messages.sendMultiMedia returned no messages"));
        }
        messages.sort_unstable_by_key(|m| m.id);
        Ok(messages)
    }
}

caption_setters!(CopyMediaGroup);
send_builder!(CopyMediaGroup, Vec<Message>);

#[cfg(test)]
pub(super) mod tests {
    use crate::Client;
    use crate::raw::{Serializable, base, functions, types};
    use crate::types::Message;
    use crate::types::messages_and_media::media::tests::document_media;
    use crate::utils::get_peer;

    /// What `messages.getMessages` answers for an album of two documents, messages 8 and 9 of chat -6.
    pub(in crate::methods::messages) fn album() -> Vec<u8> {
        let message = |id| {
            let media = Some(document_media("application/pdf", Vec::new()));
            let message = types::Message { grouped_id: Some(1), media, ..Message::bare(id, get_peer(-6), 0) };
            base::Message::Message(Box::new(message))
        };
        let messages = types::messages::Messages {
            messages: vec![message(8), message(9)],
            topics: Vec::new(),
            chats: Vec::new(),
            users: Vec::new(),
        };
        base::messages::Messages::Messages(Box::new(messages)).to_bytes()
    }

    #[tokio::test]
    async fn copied_album_items_take_ids_counted_from_the_chosen_one() {
        let (client, mut rx) = Client::scripted_raw(vec![Ok(album())]);
        let _ = client.copy_media_group(-5, -6, 8).random_id(42).await;
        rx.try_recv().expect("the album wasn't read");

        let item = |random_id| {
            let document = types::InputDocument { id: 1, access_hash: 2, file_reference: vec![3] };
            let document = base::InputDocument::InputDocument(Box::new(document));
            let media = base::InputMedia::InputMediaDocument(Box::new(types::InputMediaDocument::new(document)));
            let single = types::InputSingleMedia::new(media, random_id, String::new());
            base::InputSingleMedia::InputSingleMedia(Box::new(single))
        };
        let peer = base::InputPeer::InputPeerChat(types::InputPeerChat { chat_id: 5 });
        // 42, then 42 + 0x9E3779B97F4A7C15.
        let items = vec![item(42), item(0x9E37_79B9_7F4A_7C3F_u64 as i64)];
        let expected = functions::messages::SendMultiMedia::new(peer, items);
        assert_eq!(rx.try_recv().expect("no request sent"), expected.to_bytes());
    }
}
