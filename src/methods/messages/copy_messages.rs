use super::forward_messages::request;
use super::send_options::{SendOptions, send_builder};
use crate::Client;
use crate::errors::{Error, Result};
use crate::raw::base;
use crate::types::PeerRef;

#[must_use = "a request does nothing until it is awaited"]
/// Request built by [`Client::copy_messages`]. Awaiting it returns the ids of the copies.
pub struct CopyMessages<'a> {
    client: &'a Client,
    chat_id: PeerRef,
    from_chat_id: PeerRef,
    message_ids: &'a [i32],
    remove_caption: bool,
    options: SendOptions,
}

impl Client {
    /// Copies `message_ids` to `chat_id` without links to the originals.
    ///
    /// Takes 1 to 100 ids, otherwise it returns `Error::InvalidArgument`. Returns the ids of the copies in request
    /// order, leaving out any copy Telegram didn't report. `Error::Unexpected` means the reply held no update list,
    /// so the copies may already exist: check the destination chat before sending again.
    ///
    /// A client in Bot API mode copies them with one `copyMessages`, which takes no reply, effect or paid broadcast:
    /// those fail with `bot_api::Unsupported`. When Telegram skips a message it can't copy, the ids that remain come
    /// in the order of the originals' ids instead of the request's.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let ids = client.copy_messages("me", -1001234567890, &[10, 11]).await?;
    /// # Ok(()) }
    /// ```
    pub fn copy_messages<'a>(
        &'a self,
        chat_id: impl Into<PeerRef>,
        from_chat_id: impl Into<PeerRef>,
        message_ids: &'a [i32],
    ) -> CopyMessages<'a> {
        CopyMessages {
            client: self,
            chat_id: chat_id.into(),
            from_chat_id: from_chat_id.into(),
            message_ids,
            remove_caption: false,
            options: SendOptions::default(),
        }
    }
}

impl CopyMessages<'_> {
    /// Drops the captions of copied media.
    /// Off unless called.
    pub fn remove_caption(mut self) -> Self {
        self.remove_caption = true;
        self
    }

    async fn send(self) -> Result<Vec<i32>> {
        if !(1..=100).contains(&self.message_ids.len()) {
            return Err(Error::InvalidArgument("copies take 1 to 100 message ids"));
        }
        let client = self.client;
        let (chat_id, to_peer) = client.resolve(&self.chat_id).await?;
        let from_peer = client.resolve(&self.from_chat_id).await?.1;
        // Like forwards, the topic goes in top_msg_id, so the reply carries none.
        let reply_to = self.options.input_reply_to(client, chat_id, None).await?;
        let paid = self.options.allow_paid_broadcast;
        let mut request = request(from_peer, to_peer, self.message_ids, reply_to, self.options);
        request.drop_author = true;
        request.drop_media_captions = self.remove_caption;
        // Over the Bot API one `copyMessages` copies them all and answers with the copies' ids.
        #[cfg(feature = "bot-api")]
        if let Some(bot) = client.0.bot_api.as_deref() {
            let copy = || bot.copy_messages(&request);
            return crate::bot_api::media::retrying(client, "copyMessages", copy).await;
        }
        let updates = client.invoke_to_chat(chat_id, paid, &request).await?;
        sent_ids(&updates, &request.random_id)
    }
}

send_builder!(CopyMessages, Vec<i32>);

fn sent_ids(updates: &base::Updates, random_ids: &[i64]) -> Result<Vec<i32>> {
    let updates = match updates {
        base::Updates::Updates(u) => &u.updates,
        base::Updates::UpdatesCombined(u) => &u.updates,
        _ => return Err(Error::Unexpected("messages.forwardMessages returned no update list")),
    };
    let sent_id = |r: &i64| {
        updates.iter().find_map(|u| match u {
            base::Update::UpdateMessageID(u) if u.random_id == *r => Some(u.id),
            _ => None,
        })
    };
    Ok(random_ids.iter().filter_map(sent_id).collect())
}

#[cfg(test)]
mod tests {
    use super::sent_ids;
    use crate::raw::{base, types};

    #[test]
    fn keeps_request_order_and_skips_missing() {
        let update = |random_id, id| base::Update::UpdateMessageID(Box::new(types::UpdateMessageID { id, random_id }));
        let updates = base::Updates::Updates(Box::new(types::Updates {
            updates: vec![update(30, 12), base::Update::UpdateConfig, update(10, 11)],
            users: Vec::new(),
            chats: Vec::new(),
            date: 0,
            seq: 0,
        }));
        assert_eq!(sent_ids(&updates, &[10, 20, 30]).unwrap(), [11, 12]);
        assert!(sent_ids(&base::Updates::UpdatesTooLong, &[10]).is_err());
    }
}
