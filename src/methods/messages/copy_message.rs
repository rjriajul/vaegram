use super::send_options::{SendOptions, caption_setters, send_builder};
use crate::Client;
use crate::enums::ParseMode;
use crate::errors::{Error, Result};
use crate::raw::{base, types};
use crate::types::messages_and_media::{input_document_of, input_photo_of};
use crate::types::{Message, PeerRef, Text, Widget};

#[must_use = "a request does nothing until it is awaited"]
/// Request built by [`Client::copy_message`]. Awaiting it returns the new [`Message`].
pub struct CopyMessage<'a> {
    client: &'a Client,
    chat_id: PeerRef,
    from_chat_id: PeerRef,
    message_id: i32,
    caption: Option<Text>,
    parse_mode: Option<ParseMode>,
    options: SendOptions,
    // The message to copy when the caller already holds it.
    held: Option<Box<types::Message>>,
    // Whether `held` is fetched anew once Telegram no longer takes its file reference.
    or_fetch: bool,
    video_start_timestamp: Option<i32>,
}

impl Client {
    /// Copies a message to `chat_id` without a link to the original.
    ///
    /// Only bots can send widgets; Telegram decides whether a widget copy is allowed.
    ///
    /// Returns the copy as a [`Message`].
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.copy_message("me", -1001234567890, 10).await?;
    /// # Ok(()) }
    /// ```
    pub fn copy_message(
        &self,
        chat_id: impl Into<PeerRef>,
        from_chat_id: impl Into<PeerRef>,
        message_id: i32,
    ) -> CopyMessage<'_> {
        CopyMessage {
            client: self,
            chat_id: chat_id.into(),
            from_chat_id: from_chat_id.into(),
            message_id,
            caption: None,
            parse_mode: None,
            options: SendOptions::default(),
            held: None,
            or_fetch: false,
            video_start_timestamp: None,
        }
    }
}

impl CopyMessage<'_> {
    /// Replaces the caption of the copied media, 0-1024 characters after parsing. Ignored when the source has no
    /// media. Without it the copy keeps the original caption.
    pub fn caption(mut self, caption: impl Into<Text>) -> Self {
        self.caption = Some(caption.into());
        self
    }

    /// Copies `message` as it is instead of fetching `message_id` from `from_chat_id`.
    pub(crate) fn held(mut self, message: Box<types::Message>) -> Self {
        self.held = Some(message);
        self
    }

    /// With [`held`](Self::held): when its file reference has expired, fetches the message by id and copies that.
    pub(crate) fn or_fetch(mut self) -> Self {
        self.or_fetch = true;
        self
    }

    /// Starts the copied video playing at this many seconds (the media's `video_timestamp`), replacing the start
    /// time of the source. Ignored when the source is not a video.
    pub fn video_start_timestamp(mut self, seconds: i32) -> Self {
        self.video_start_timestamp = Some(seconds);
        self
    }

    async fn send(mut self) -> Result<Message> {
        let client = self.client;
        // The Bot API can't read the source, and doesn't need to: `copyMessage` copies it by id.
        #[cfg(feature = "bot-api")]
        if let Some(bot) = client.0.bot_api.as_deref() {
            let parse_mode = self.parse_mode;
            let caption = self.caption.take().map(|caption| (caption, parse_mode));
            let (source, start) = ((&self.from_chat_id, self.message_id), self.video_start_timestamp);
            return bot.copy_message(client, &self.chat_id, source, caption, start, self.options).await;
        }
        if let Some(held) = self.held.take() {
            match self.send_copy(*held).await {
                // Telegram refused the send, so nothing was posted and it can go again.
                Err(error) if self.or_fetch && error.is_file_reference_error() => {}
                sent => return sent,
            }
        }
        let (mut found, _) = client.get_raw_messages(self.from_chat_id.clone(), &[self.message_id]).await?;
        let source = found.pop().flatten().ok_or(Error::Unexpected("getMessages returned no message to copy"))?;
        self.send_copy(*source).await
    }

    async fn send_copy(&self, source: types::Message) -> Result<Message> {
        let client = self.client;
        let mut options = self.options.clone();
        options.no_webpage = !matches!(source.media, Some(base::MessageMedia::MessageMediaWebPage(_)));
        options.invert_media = source.invert_media;
        let is_video = source.media.as_ref().is_some_and(is_video);
        let mut media = source.media.map(input_media).transpose()?.flatten();
        if let (true, Some(seconds), Some(base::InputMedia::InputMediaDocument(document))) =
            (is_video, self.video_start_timestamp, media.as_mut())
        {
            document.video_timestamp = Some(seconds);
        }
        let text = match (self.caption.clone(), media.is_some()) {
            (Some(caption), true) => {
                let (text, entities) = client.write_text(caption, self.parse_mode).await?;
                (text, (!entities.is_empty()).then_some(entities))
            }
            _ => (source.message, input_entities(client, source.entities).await?),
        };
        client.send_parsed(self.chat_id.clone(), media, text, None, options).await
    }
}

caption_setters!(CopyMessage);
send_builder!(CopyMessage);

/// Received mentions carry a bare user id; sending them needs the user's access hash.
pub(super) async fn input_entities(
    client: &Client,
    entities: Option<Vec<base::MessageEntity>>,
) -> Result<Option<Vec<base::MessageEntity>>> {
    match entities {
        Some(entities) => Ok(Some(client.resolve_mentions(entities).await?)),
        None => Ok(None),
    }
}

pub(super) fn input_media(media: base::MessageMedia) -> Result<Option<base::InputMedia>> {
    use base::MessageMedia as M;
    let unsupported = Error::Unexpected("getMessages returned media that can't be copied");
    let media = match media {
        M::MessageMediaEmpty | M::MessageMediaWebPage(_) => return Ok(None),
        M::MessageMediaWidget(m) => match m.widget_id {
            // A shared widget stays the same object, so its shared data keeps following edits; Telegram refuses
            // the id when the copying bot didn't create it.
            Some(widget_id) => {
                base::InputMedia::InputMediaWidgetId(Box::new(types::InputMediaWidgetId { widget_id, chat_data: None }))
            }
            None => {
                let html = Widget::parse(&m)
                    .ok_or(Error::InvalidArgument("widget payload could not be inflated as UTF-8 HTML"))?
                    .html;
                base::InputMedia::InputMediaWidget(Box::new(types::InputMediaWidget {
                    allow_queries: m.can_query,
                    shared_widget: false,
                    width: m.width,
                    height: m.height,
                    html,
                    public_data: m.public_data,
                    chat_data: None,
                }))
            }
        },
        M::MessageMediaPhoto(m) => {
            let id = m.photo.and_then(input_photo_of).ok_or(unsupported)?;
            let video = m.video.and_then(input_document_of);
            let photo = types::InputMediaPhoto {
                spoiler: m.spoiler,
                live_photo: video.is_some(),
                id,
                ttl_seconds: m.ttl_seconds,
                video,
            };
            base::InputMedia::InputMediaPhoto(Box::new(photo))
        }
        M::MessageMediaDocument(m) => {
            let document = types::InputMediaDocument {
                spoiler: m.spoiler,
                id: m.document.and_then(input_document_of).ok_or(unsupported)?,
                video_cover: m.video_cover.and_then(input_photo_of),
                video_timestamp: m.video_timestamp,
                ttl_seconds: m.ttl_seconds,
                query: None,
            };
            base::InputMedia::InputMediaDocument(Box::new(document))
        }
        M::MessageMediaGeo(m) => {
            let geo_point = input_geo_point(m.geo).ok_or(unsupported)?;
            base::InputMedia::InputMediaGeoPoint(Box::new(types::InputMediaGeoPoint { geo_point }))
        }
        M::MessageMediaVenue(m) => {
            let venue = types::InputMediaVenue {
                geo_point: input_geo_point(m.geo).ok_or(unsupported)?,
                title: m.title,
                address: m.address,
                provider: m.provider,
                venue_id: m.venue_id,
                venue_type: m.venue_type,
            };
            base::InputMedia::InputMediaVenue(Box::new(venue))
        }
        M::MessageMediaContact(m) => {
            let contact = types::InputMediaContact {
                phone_number: m.phone_number,
                first_name: m.first_name,
                last_name: m.last_name,
                vcard: m.vcard,
            };
            base::InputMedia::InputMediaContact(Box::new(contact))
        }
        M::MessageMediaDice(m) => {
            base::InputMedia::InputMediaDice(Box::new(types::InputMediaDice { emoticon: m.emoticon }))
        }
        _ => return Err(unsupported),
    };
    Ok(Some(media))
}

fn input_geo_point(geo: base::GeoPoint) -> Option<base::InputGeoPoint> {
    match geo {
        base::GeoPoint::GeoPoint(g) => {
            let point = types::InputGeoPoint { lat: g.lat, long: g.long, accuracy_radius: g.accuracy_radius };
            Some(base::InputGeoPoint::InputGeoPoint(Box::new(point)))
        }
        base::GeoPoint::GeoPointEmpty => None,
    }
}

/// Whether `media` is a video: Telegram flags it, or the document carries video attributes.
fn is_video(media: &base::MessageMedia) -> bool {
    let base::MessageMedia::MessageMediaDocument(m) = media else { return false };
    m.video
        || matches!(&m.document, Some(base::Document::Document(d))
            if d.attributes.iter().any(|a| matches!(a, base::DocumentAttribute::DocumentAttributeVideo(_))))
}

#[cfg(test)]
mod tests {
    use crate::Client;
    use crate::raw::{Serializable, base, types};
    use crate::types::Message;
    use crate::utils::get_peer;

    /// A messages.getMessages answer holding message 3 of chat -6: a video that starts at 5 seconds, or a PDF.
    fn found(video: bool) -> Vec<u8> {
        let document = types::Document {
            id: 1,
            access_hash: 2,
            file_reference: vec![3],
            date: 4,
            mime_type: if video { "video/mp4" } else { "application/pdf" }.into(),
            size: 5,
            thumbs: None,
            video_thumbs: None,
            dc_id: 2,
            attributes: Vec::new(),
        };
        let media = types::MessageMediaDocument {
            nopremium: false,
            spoiler: false,
            video,
            round: false,
            voice: false,
            document: Some(base::Document::Document(Box::new(document))),
            alt_documents: None,
            video_cover: None,
            video_timestamp: video.then_some(5),
            ttl_seconds: None,
        };
        let mut source = Message::bare(3, get_peer(-6), 0);
        source.media = Some(base::MessageMedia::MessageMediaDocument(Box::new(media)));
        let found = types::messages::Messages {
            messages: vec![base::Message::Message(Box::new(source))],
            topics: Vec::new(),
            chats: Vec::new(),
            users: Vec::new(),
        };
        base::messages::Messages::Messages(Box::new(found)).to_bytes()
    }

    /// Copies message 3 with a start time of 15 seconds and returns the sendMedia body.
    async fn copied(video: bool) -> Vec<u8> {
        let (client, mut rx) = Client::scripted_raw(vec![Ok(found(video))]);
        let _ = client.copy_message(-5, -6, 3).video_start_timestamp(15).await;
        rx.try_recv().expect("no getMessages sent");
        rx.try_recv().expect("no sendMedia sent")
    }

    fn input_document(video_timestamp: Option<i32>) -> Vec<u8> {
        let id = types::InputDocument { id: 1, access_hash: 2, file_reference: vec![3] };
        let media = types::InputMediaDocument {
            spoiler: false,
            id: base::InputDocument::InputDocument(Box::new(id)),
            video_cover: None,
            video_timestamp,
            ttl_seconds: None,
            query: None,
        };
        base::InputMedia::InputMediaDocument(Box::new(media)).to_bytes()
    }

    #[tokio::test]
    async fn the_video_start_timestamp_replaces_the_source_one() {
        let (body, expected) = (copied(true).await, input_document(Some(15)));
        assert!(body.windows(expected.len()).any(|w| w == expected), "the copy kept the source start time");
    }

    #[tokio::test]
    async fn the_video_start_timestamp_skips_other_documents() {
        let (body, expected) = (copied(false).await, input_document(None));
        assert!(body.windows(expected.len()).any(|w| w == expected), "a non-video got a start time");
    }

    #[test]
    fn copies_a_shared_widget_by_its_id() {
        let widget = types::MessageMediaWidget {
            is_copy: false,
            can_query: true,
            background_query: false,
            width: 0,
            height: 0,
            payload: Vec::new(),
            public_data: Some("public".into()),
            public_data_hash: Some(1),
            chat_data: Some("private".into()),
            widget_id: Some(77),
        };
        let media = super::input_media(base::MessageMedia::MessageMediaWidget(Box::new(widget))).unwrap();
        let expected = types::InputMediaWidgetId { widget_id: 77, chat_data: None };
        assert_eq!(media, Some(base::InputMedia::InputMediaWidgetId(Box::new(expected))));
    }

    #[tokio::test]
    async fn copies_a_widget_as_input_media() {
        use std::io::Write;
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(b"<b>hello</b>").unwrap();
        let widget = types::MessageMediaWidget {
            is_copy: false,
            can_query: true,
            background_query: false,
            width: 123,
            height: 45,
            payload: encoder.finish().unwrap(),
            public_data: Some("public".into()),
            public_data_hash: Some(99),
            chat_data: Some("private".into()),
            widget_id: None,
        };
        let mut source = Message::bare(3, get_peer(-6), 0);
        source.media = Some(base::MessageMedia::MessageMediaWidget(Box::new(widget)));
        let found = types::messages::Messages {
            messages: vec![base::Message::Message(Box::new(source))],
            topics: Vec::new(),
            chats: Vec::new(),
            users: Vec::new(),
        };
        let response = base::messages::Messages::Messages(Box::new(found)).to_bytes();
        let (client, mut sent) = Client::scripted_raw(vec![Ok(response)]);
        let _ = client.copy_message(-5, -6, 3).await;
        sent.try_recv().expect("no getMessages sent");
        let body = sent.try_recv().expect("no sendMedia sent");
        let expected = base::InputMedia::InputMediaWidget(Box::new(types::InputMediaWidget {
            allow_queries: true,
            shared_widget: false,
            width: 123,
            height: 45,
            html: "<b>hello</b>".into(),
            public_data: Some("public".into()),
            chat_data: None,
        }))
        .to_bytes();
        assert!(body.windows(expected.len()).any(|window| window == expected));
    }
}
