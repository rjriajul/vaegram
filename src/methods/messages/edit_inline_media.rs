use crate::Client;
use crate::errors::{Error, Result};
use crate::methods::accepted;
use crate::raw::{base, functions};
use crate::types::{InlineMessageId, InputMedia, ReplyMarkup};

#[must_use = "a request does nothing until it is awaited"]
/// Request built by [`Client::edit_inline_media`].
pub struct EditInlineMedia<'a> {
    client: &'a Client,
    inline_message_id: InlineMessageId,
    media: InputMedia<'a>,
    reply_markup: Option<ReplyMarkup>,
    business_connection_id: Option<String>,
}

impl Client {
    /// Replaces the media of an inline message.
    ///
    /// A new file is uploaded and stored on Telegram first, without a message, and the edit then names the stored
    /// file. The caption in `media` is sent with it.
    ///
    /// A client in Bot API mode can't upload here: media that needs it makes awaiting return
    /// `Error::InvalidArgument`. An inline message id the Bot API layer couldn't decode is refused the same way,
    /// without sending anything.
    ///
    /// ```no_run
    /// # async fn f(
    /// #     client: &vaegram::Client,
    /// #     inline_message_id: vaegram::types::InlineMessageId,
    /// #     media: vaegram::types::InputMedia<'_>,
    /// # ) -> vaegram::Result<()> {
    /// client.edit_inline_media(inline_message_id, media).await?;
    /// # Ok(()) }
    /// ```
    pub fn edit_inline_media<'a>(
        &'a self,
        inline_message_id: InlineMessageId,
        media: InputMedia<'a>,
    ) -> EditInlineMedia<'a> {
        EditInlineMedia { client: self, inline_message_id, media, reply_markup: None, business_connection_id: None }
    }
}

impl EditInlineMedia<'_> {
    /// Attaches a reply markup to the edited message.
    /// No reply markup is sent unless this is called.
    pub fn reply_markup(mut self, markup: impl Into<ReplyMarkup>) -> Self {
        self.reply_markup = Some(markup.into());
        self
    }

    /// Edits a message sent through a business connection.
    /// Without it the edit is sent as the account itself.
    pub fn business_connection_id(mut self, id: impl Into<String>) -> Self {
        self.business_connection_id = Some(id.into());
        self
    }

    async fn send(self) -> Result<()> {
        ReplyMarkup::validate_option(self.reply_markup.as_ref())?;
        if self.inline_message_id.is_placeholder() {
            return Err(Error::InvalidArgument("the Bot API sent an inline message id this layer can't decode"));
        }
        let client = self.client;
        #[cfg(feature = "bot-api")]
        if client.0.bot_api.is_some() && self.media.uploads() {
            return Err(Error::InvalidArgument(
                "over the Bot API an inline message can't take a new upload, only a stored file",
            ));
        }
        // The message's chat is unknown, so the file is stored for the bot itself: Telegram answers inputPeerEmpty with
        // PEER_ID_INVALID, whatever its docs say. Uploaded parts stay on this client's data center while the edit goes
        // to the message's, so the edit names the stored file.
        let (peer, business) = (base::InputPeer::InputPeerSelf, self.business_connection_id.as_deref());
        let mut media = client.input_media(&peer, &self.media, None, business).await?;
        if self.media.uploads() {
            media = client.upload_media(&peer, media, business).await?;
        }
        let (message, entities) = client.write_text(self.media.caption, self.media.parse_mode).await?;
        let dc_id = self.inline_message_id.dc_id();
        let request = functions::messages::EditInlineBotMessage {
            no_webpage: false,
            invert_media: self.media.show_caption_above_media,
            transcribed: false,
            id: self.inline_message_id.0,
            message: Some(message),
            transcription_timestamps: None,
            media: Some(media),
            reply_markup: ReplyMarkup::write_option(self.reply_markup.as_ref(), self.client).await?,
            entities: (!entities.is_empty()).then_some(entities),
            rich_message: None,
        };
        accepted(client.invoke_inline_on_behalf(dc_id, self.business_connection_id, request).await?)
    }
}

into_future!(EditInlineMedia, ());

#[cfg(test)]
mod tests {
    use crate::Client;
    use crate::raw::{Serializable, base, functions, types};
    use crate::session::{Session, init_connection};
    use crate::types::{InlineMessageId, InputMedia, UploadedFile};

    fn id(dc_id: i32) -> base::InputBotInlineMessageID {
        let id = types::InputBotInlineMessageID64 { dc_id, owner_id: 5, id: 6, access_hash: 7 };
        base::InputBotInlineMessageID::InputBotInlineMessageID64(Box::new(id))
    }

    fn file() -> base::InputFile {
        let file = types::InputFile { id: 7, parts: 1, name: "a.jpg".into(), md5_checksum: String::new() };
        base::InputFile::InputFile(Box::new(file))
    }

    /// What `messages.uploadMedia` answers for a photo.
    fn stored() -> Vec<u8> {
        let photo = types::Photo {
            has_stickers: false,
            id: 1,
            access_hash: 2,
            file_reference: vec![3],
            date: 0,
            sizes: Vec::new(),
            video_sizes: None,
            dc_id: 2,
        };
        let media = types::MessageMediaPhoto {
            spoiler: false,
            live_photo: false,
            photo: Some(base::Photo::Photo(Box::new(photo))),
            ttl_seconds: None,
            video: None,
        };
        base::MessageMedia::MessageMediaPhoto(Box::new(media)).to_bytes()
    }

    fn upload(business_connection_id: Option<&str>) -> Vec<u8> {
        let media = types::InputMediaUploadedPhoto {
            spoiler: true,
            live_photo: false,
            file: file(),
            stickers: None,
            ttl_seconds: None,
            video: None,
        };
        let request = functions::messages::UploadMedia {
            business_connection_id: business_connection_id.map(Into::into),
            peer: base::InputPeer::InputPeerSelf,
            media: base::InputMedia::InputMediaUploadedPhoto(Box::new(media)),
        };
        request.to_bytes()
    }

    fn edit(dc_id: i32) -> functions::messages::EditInlineBotMessage {
        let photo = types::InputPhoto { id: 1, access_hash: 2, file_reference: vec![3] };
        let media = types::InputMediaPhoto {
            spoiler: true,
            live_photo: false,
            id: base::InputPhoto::InputPhoto(Box::new(photo)),
            ttl_seconds: None,
            video: None,
        };
        functions::messages::EditInlineBotMessage {
            no_webpage: false,
            invert_media: false,
            transcribed: false,
            id: id(dc_id),
            message: Some("new".into()),
            transcription_timestamps: None,
            media: Some(base::InputMedia::InputMediaPhoto(Box::new(media))),
            reply_markup: None,
            entities: None,
            rich_message: None,
        }
    }

    #[tokio::test]
    async fn an_upload_is_stored_at_home_and_edited_in_the_messages_dc() {
        let (client, mut home) = Client::scripted_raw(vec![Ok(stored())]);
        let (foreign, mut away) = Session::scripted(vec![Ok(true.to_bytes())]);
        client.0.transfers.insert(client.dc(4).unwrap(), &foreign);

        let file = UploadedFile(file());
        let media = InputMedia::photo(&file).has_spoiler().caption("new");
        client.edit_inline_media(InlineMessageId(id(4)), media).await.unwrap();
        assert_eq!(home.try_recv().expect("nothing was stored"), upload(None));
        assert!(home.try_recv().is_err(), "the edit went to the home data center");
        let expected = init_connection(client.0.api_id, &client.0.options, edit(4)).to_bytes();
        assert_eq!(away.try_recv().expect("no edit sent"), expected);
    }

    #[tokio::test]
    async fn a_business_edit_stores_its_upload_for_the_connection() {
        let (client, mut sent) = Client::scripted_raw(vec![Ok(stored()), Ok(true.to_bytes())]);
        let file = UploadedFile(file());
        let media = InputMedia::photo(&file).has_spoiler().caption("new");
        let request = client.edit_inline_media(InlineMessageId(id(2)), media).business_connection_id("conn");
        request.await.unwrap();
        assert_eq!(sent.try_recv().expect("nothing was stored"), upload(Some("conn")));
        let expected = functions::InvokeWithBusinessConnection { connection_id: "conn".into(), query: edit(2) };
        assert_eq!(sent.try_recv().expect("no edit sent"), expected.to_bytes());
        assert!(sent.try_recv().is_err());
    }
}
