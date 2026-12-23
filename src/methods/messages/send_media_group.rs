use super::send_options::{SendOptions, send_builder};
use crate::Client;
use crate::errors::{Error, Result};
use crate::raw::{base, functions, types};
use crate::session::transfer::try_join_all;
use crate::types::{InputMedia, Message, PeerRef};

/// Request built by [`Client::send_media_group`].
#[must_use = "a request does nothing until it is awaited"]
pub struct SendMediaGroup<'a> {
    client: &'a Client,
    chat_id: PeerRef,
    media: Vec<InputMedia<'a>>,
    options: SendOptions,
}

impl Client {
    /// Sends 2 to 10 photos and videos, only audio, or only documents as one album.
    ///
    /// Awaiting the request uploads the files and returns the sent [`Message`]s sorted by id. An album can't be a
    /// suggested post, and any other item count fails with `Error::InvalidArgument`.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.send_media_group("me", vec![vaegram::types::InputMedia::photo("photo.jpg")]).await?;
    /// # Ok(()) }
    /// ```
    pub fn send_media_group<'a>(
        &'a self,
        chat_id: impl Into<PeerRef>,
        media: impl IntoIterator<Item = InputMedia<'a>>,
    ) -> SendMediaGroup<'a> {
        let media = media.into_iter().collect();
        SendMediaGroup { client: self, chat_id: chat_id.into(), media, options: SendOptions::default() }
    }
}

impl SendMediaGroup<'_> {
    async fn send(self) -> Result<Vec<Message>> {
        let (client, options) = (self.client, self.options);
        if options.suggested_post_parameters.is_some() {
            return Err(Error::InvalidArgument("an album can't be a suggested post"));
        }
        if options.schedule_repeat_period.is_some() {
            return Err(Error::InvalidArgument("an album can't repeat: sendMultiMedia has no repeat period"));
        }
        if !(2..=10).contains(&self.media.len()) {
            return Err(Error::InvalidArgument("an album holds 2 to 10 items"));
        }
        // Over the Bot API the files go in the `sendMediaGroup` request: nothing is uploaded first.
        #[cfg(feature = "bot-api")]
        if let Some(bot) = client.0.bot_api.as_deref() {
            return bot.send_media_group(client, &self.chat_id, self.media, options).await;
        }
        let (chat_id, peer) = client.resolve(&self.chat_id).await?;
        let invert_media = self.media.iter().any(|m| m.show_caption_above_media);
        let business = options.business_connection_id.as_deref();
        let items = self.media.into_iter().enumerate();
        let items = items.map(|(i, item)| single_media(client, &peer, item, options.random_id(i), business));
        let multi_media = try_join_all(items).await?;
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
        let paid = options.allow_paid_broadcast;
        let updates = client.invoke_business_for_chat(chat_id, paid, business, request).await?.0;
        let mut messages: Vec<_> = Message::all_from_updates(client, updates).collect();
        if messages.is_empty() {
            return Err(Error::Unexpected("messages.sendMultiMedia returned no messages"));
        }
        messages.sort_unstable_by_key(|m| m.id);
        Ok(messages)
    }
}

async fn single_media(
    client: &Client,
    peer: &base::InputPeer,
    item: InputMedia<'_>,
    random_id: i64,
    business: Option<&str>,
) -> Result<base::InputSingleMedia> {
    let media = client.upload_media(peer, client.input_media(peer, &item, None, business).await?, business).await?;
    let (message, entities) = client.write_text(item.caption, item.parse_mode).await?;
    let entities = (!entities.is_empty()).then_some(entities);
    let single = types::InputSingleMedia { media, random_id, message, entities };
    Ok(base::InputSingleMedia::InputSingleMedia(Box::new(single)))
}

impl SendMediaGroup<'_> {
    /// Sends on behalf of the business account behind this connection id.
    /// Without it the album is sent as the account itself.
    pub fn business_connection_id(mut self, id: impl Into<String>) -> Self {
        self.options.business_connection_id = Some(id.into());
        self
    }
}

send_builder!(SendMediaGroup, Vec<Message>);

impl crate::methods::OnBehalf for SendMediaGroup<'_> {
    fn business_connection(&mut self) -> &mut Option<String> {
        &mut self.options.business_connection_id
    }
}

#[cfg(test)]
mod tests {
    use crate::Client;
    use crate::client::sent;
    use crate::raw::{Identifiable, Serializable, base, functions, types};
    use crate::types::messages_and_media::Source;
    use crate::types::{FileSource, InputMedia};

    const PHOTO: &str = "AgACAgIAAxkBAAIENGfeY4AfRquwTL2LpDrzqvFMVNt_AAIG9DEbXX3wSq3oI7t_PqQGAQADAgADbQADNgQ";

    #[tokio::test]
    async fn a_business_album_goes_through_the_connection() {
        let (client, mut rx) = Client::recording_raw();
        client.0.caches.know_business("conn", 7, 2);
        let photo = || InputMedia::photo(FileSource::file_id(PHOTO).unwrap());
        let album = client.send_media_group(-5, [photo(), photo()]).business_connection_id("conn");
        assert_eq!(
            sent(&mut rx, album).await,
            functions::InvokeWithBusinessConnection::<functions::messages::SendMultiMedia>::CONSTRUCTOR_ID
        );
    }

    #[tokio::test]
    async fn album_items_take_ids_counted_from_the_chosen_one() {
        let (client, mut rx) = Client::recording_raw();
        let photo = || InputMedia::photo(FileSource::file_id(PHOTO).unwrap());
        let item = |random_id| {
            let Source::Stored(media) = FileSource::file_id(PHOTO).unwrap().0 else { panic!("not a stored file") };
            let single = types::InputSingleMedia::new(media, random_id, String::new());
            base::InputSingleMedia::InputSingleMedia(Box::new(single))
        };
        let peer = base::InputPeer::InputPeerChat(types::InputPeerChat { chat_id: 5 });
        // 42, then 42 + 0x9E3779B97F4A7C15.
        let items = vec![item(42), item(0x9E37_79B9_7F4A_7C3F_u64 as i64)];
        let expected = functions::messages::SendMultiMedia::new(peer, items).to_bytes();
        for _ in 0..2 {
            let _ = client.send_media_group(-5, [photo(), photo()]).random_id(42).await;
            assert_eq!(rx.try_recv().expect("no request sent"), expected);
        }
    }

    #[tokio::test]
    async fn an_album_refuses_a_repeat_period() {
        let (client, mut rx) = Client::recording_raw();
        let photo = || InputMedia::photo(FileSource::file_id(PHOTO).unwrap());
        let album = client.send_media_group(-5, [photo(), photo()]).schedule_date(1_900_000_000);
        let result = album.schedule_repeat_period(86_400).await;
        assert!(matches!(result, Err(crate::errors::Error::InvalidArgument(_))));
        assert!(rx.try_recv().is_err());
    }
}
