use super::send_options::{SendOptions, send_builder};
use crate::Client;
use crate::errors::Result;
use crate::types::{InputRichMessage, Message, PeerRef};

/// Request built by [`Client::send_rich_message`].
#[must_use = "a request does nothing until it is awaited"]
pub struct SendRichMessage<'a> {
    client: &'a Client,
    chat_id: PeerRef,
    rich_message: InputRichMessage,
    options: SendOptions,
}

impl Client {
    /// Sends a message built from an [`InputRichMessage`]: blocks, HTML or Markdown. Bots only: Telegram answers a
    /// user account with `RICH_MESSAGE_UNSUPPORTED`.
    ///
    /// Awaiting the request returns the sent [`Message`].
    ///
    /// A client in Bot API mode sends HTML and Markdown without embedded files; blocks and files fail with
    /// `bot_api::Unsupported`.
    ///
    /// ```no_run
    /// # async fn f(
    /// #     client: &vaegram::Client,
    /// #     rich_message: vaegram::types::InputRichMessage,
    /// # ) -> vaegram::Result<()> {
    /// let _ = client.send_rich_message("me", rich_message).await?;
    /// # Ok(()) }
    /// ```
    pub fn send_rich_message(
        &self,
        chat_id: impl Into<PeerRef>,
        rich_message: InputRichMessage,
    ) -> SendRichMessage<'_> {
        SendRichMessage { client: self, chat_id: chat_id.into(), rich_message, options: SendOptions::default() }
    }
}

impl SendRichMessage<'_> {
    async fn send(self) -> Result<Message> {
        let rich_message = self.rich_message.write(self.client).await?;
        // Over the Bot API a rich message has its own send method, which the bridge's `sendMessage` doesn't use.
        #[cfg(feature = "bot-api")]
        if let Some(bot) = self.client.0.bot_api.as_deref() {
            return bot.send_rich_message(self.client, &self.chat_id, rich_message, self.options).await;
        }
        self.client.send_parsed(self.chat_id, None, (String::new(), None), Some(rich_message), self.options).await
    }
}

send_builder!(SendRichMessage);

#[cfg(test)]
mod tests {
    use crate::Client;
    use crate::raw::{Serializable, base, types};
    use crate::types::{FileLocation, InputRichMessage, InputRichMessageMedia, Photo, RichBlock, Text};

    async fn sent_body(rich: InputRichMessage) -> Vec<u8> {
        let (client, mut rx) = Client::recording_raw();
        assert!(client.send_rich_message("me", rich).await.is_err());
        rx.try_recv().expect("no request sent")
    }

    #[tokio::test]
    async fn sets_rich_message() {
        let body = sent_body(InputRichMessage::html("<b>hi</b>").is_rtl(true)).await;
        let flags = u32::from_le_bytes(body[4..8].try_into().unwrap());
        assert_ne!(flags & 1 << 23, 0);
        let html = types::InputRichMessageHTML { rtl: true, noautolink: false, html: "<b>hi</b>".into(), files: None };
        assert!(body.ends_with(&base::InputRichMessage::InputRichMessageHTML(Box::new(html)).to_bytes()));

        let location =
            types::InputPhotoFileLocation { id: 5, access_hash: 6, file_reference: vec![7], thumb_size: "x".into() };
        let location = FileLocation::from_raw(base::InputFileLocation::InputPhotoFileLocation(Box::new(location)));
        let (file_id, file_unique_id) = (String::new(), String::new());
        let photo = Photo {
            file_id,
            file_unique_id,
            id: 5,
            width: 1,
            height: 1,
            file_size: 1,
            date: 0,
            thumbs: Vec::new(),
            location,
        };
        let media = InputRichMessageMedia::photo("pic", &photo);
        let body = sent_body(InputRichMessage::markdown("**hi**").no_autolink(true).media(media)).await;
        let photo = types::InputPhoto { id: 5, access_hash: 6, file_reference: vec![7] };
        let file = types::InputRichFilePhoto { id: "pic".into(), photo: base::InputPhoto::InputPhoto(Box::new(photo)) };
        let markdown = types::InputRichMessageMarkdown {
            rtl: false,
            noautolink: true,
            markdown: "**hi**".into(),
            files: Some(vec![base::InputRichFile::InputRichFilePhoto(Box::new(file))]),
        };
        assert!(body.ends_with(&base::InputRichMessage::InputRichMessageMarkdown(Box::new(markdown)).to_bytes()));
    }

    #[tokio::test]
    async fn short_reply_keeps_what_was_sent() {
        let short = base::Updates::UpdateShortSentMessage(Box::new(types::UpdateShortSentMessage {
            out: true,
            id: 9,
            pts: 0,
            pts_count: 0,
            date: 0,
            media: None,
            entities: None,
            ttl_period: None,
        }));
        let (client, _rx) = Client::scripted_raw(vec![Ok(short.to_bytes()), Ok(short.to_bytes())]);
        let blocks =
            InputRichMessage::blocks([RichBlock::heading(1, "Hi"), RichBlock::paragraph(Text::new().bold("there"))]);
        let message = client.send_rich_message("me", blocks).await.unwrap();
        assert_eq!((message.id, message.text()), (9, "Hi\nthere"));
        assert_eq!(message.rich_message.map(|r| r.raw.blocks.len()), Some(2));

        let message = client.send_rich_message("me", InputRichMessage::html("<h1>Hi</h1> <b>there</b>")).await.unwrap();
        assert_eq!((message.id, message.text(), message.rich_message.is_none()), (9, "Hi there", true));
    }

    #[tokio::test]
    async fn business_send_keeps_the_connection() {
        let raw = crate::types::Message::bare(9, crate::utils::get_peer(5), 0);
        let update = types::UpdateBotNewBusinessMessage {
            connection_id: "conn".into(),
            message: base::Message::Message(Box::new(raw)),
            reply_to_message: None,
            qts: 0,
        };
        let updates = base::Updates::UpdateShort(Box::new(types::UpdateShort {
            update: base::Update::UpdateBotNewBusinessMessage(Box::new(update)),
            date: 0,
        }));
        let (client, _rx) = Client::scripted_raw(vec![Ok(updates.to_bytes())]);
        client.0.caches.know_business("conn", 7, 2);
        let message =
            client.send_rich_message("me", InputRichMessage::html("hi")).business_connection_id("conn").await.unwrap();
        assert_eq!(message.business_connection_id.as_deref(), Some("conn"));
    }
}
