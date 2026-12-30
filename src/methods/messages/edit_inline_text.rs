use super::send_options::caption_setters;
use crate::Client;
use crate::enums::ParseMode;
use crate::errors::{Error, Result};
use crate::methods::accepted;
use crate::raw::{RemoteCall, functions};
use crate::types::{InlineMessageId, LinkPreviewOptions, MessageText, ReplyMarkup};

#[must_use = "a request does nothing until it is awaited"]
/// Request built by [`Client::edit_inline_text`].
pub struct EditInlineText<'a> {
    client: &'a Client,
    inline_message_id: InlineMessageId,
    text: MessageText,
    parse_mode: Option<ParseMode>,
    reply_markup: Option<ReplyMarkup>,
    show_caption_above_media: bool,
    link_preview_options: Option<LinkPreviewOptions>,
    business_connection_id: Option<String>,
    apply_client_default: bool,
}

impl Client {
    /// Replaces the text of an inline message.
    ///
    /// The text is parsed with the client's default parse mode unless [`html`](EditInlineText::html),
    /// [`markdown`](EditInlineText::markdown) or [`parse_mode`](EditInlineText::parse_mode) is set. The client's link
    /// preview default applies unless [`link_preview_options`](EditInlineText::link_preview_options) is set.
    ///
    /// An inline message id the Bot API layer couldn't decode makes awaiting return `Error::InvalidArgument`
    /// without sending anything.
    ///
    /// ```no_run
    /// # async fn f(
    /// #     client: &vaegram::Client,
    /// #     inline_message_id: vaegram::types::InlineMessageId,
    /// # ) -> vaegram::Result<()> {
    /// client.edit_inline_text(inline_message_id, "Hello").await?;
    /// # Ok(()) }
    /// ```
    pub fn edit_inline_text(
        &self,
        inline_message_id: InlineMessageId,
        text: impl Into<MessageText>,
    ) -> EditInlineText<'_> {
        EditInlineText {
            client: self,
            inline_message_id,
            text: text.into(),
            parse_mode: None,
            reply_markup: None,
            show_caption_above_media: false,
            link_preview_options: None,
            business_connection_id: None,
            apply_client_default: true,
        }
    }

    /// Sends a request about an inline message, on behalf of a business when `business_connection_id` is given.
    pub(super) async fn invoke_inline_on_behalf<R: RemoteCall>(
        &self,
        dc_id: i32,
        business_connection_id: Option<String>,
        request: R,
    ) -> Result<R::Return> {
        match business_connection_id {
            Some(connection_id) => {
                self.invoke_inline(dc_id, functions::InvokeWithBusinessConnection { connection_id, query: request })
                    .await
            }
            None => self.invoke_inline(dc_id, request).await,
        }
    }
}

impl EditInlineText<'_> {
    /// Attaches a reply markup to the edited message.
    /// No reply markup is sent unless this is called.
    pub fn reply_markup(mut self, markup: impl Into<ReplyMarkup>) -> Self {
        self.reply_markup = Some(markup.into());
        self
    }

    /// Shows the caption above the media, or the link preview above the text.
    /// Off unless called, or unless the link preview options show above the text.
    pub fn show_caption_above_media(mut self) -> Self {
        self.show_caption_above_media = true;
        self
    }

    /// Which link to preview, how, and whether to show it above the text.
    /// Replaces the client default, which applies unless this is called; caption edits never apply it.
    pub fn link_preview_options(mut self, options: LinkPreviewOptions) -> Self {
        self.link_preview_options = Some(options);
        self
    }

    /// Edits a message sent through a business connection.
    /// Without it the edit is sent as the account itself.
    pub fn business_connection_id(mut self, id: impl Into<String>) -> Self {
        self.business_connection_id = Some(id.into());
        self
    }

    /// For caption edits: the client's link preview default is meant for text, not for moving captions.
    pub(crate) fn without_client_default(mut self) -> Self {
        self.apply_client_default = false;
        self
    }

    async fn send(self) -> Result<()> {
        ReplyMarkup::validate_option(self.reply_markup.as_ref())?;
        if self.inline_message_id.is_placeholder() {
            return Err(Error::InvalidArgument("the Bot API sent an inline message id this layer can't decode"));
        }
        let client = self.client;
        let preview = if self.apply_client_default {
            client.link_preview(self.link_preview_options.as_ref())
        } else {
            self.link_preview_options.clone()
        }
        .map(|o| o.resolve())
        .unwrap_or_default();
        let no_webpage = preview.no_webpage;
        let (message, entities, rich_message) = self.text.write(client, self.parse_mode).await?;
        let dc_id = self.inline_message_id.dc_id();
        let request = functions::messages::EditInlineBotMessage {
            no_webpage,
            invert_media: self.show_caption_above_media || preview.invert_media,
            transcribed: false,
            id: self.inline_message_id.0,
            message,
            transcription_timestamps: None,
            media: if no_webpage { None } else { preview.media },
            reply_markup: ReplyMarkup::write_option(self.reply_markup.as_ref(), self.client).await?,
            entities,
            rich_message,
        };
        accepted(client.invoke_inline_on_behalf(dc_id, self.business_connection_id, request).await?)
    }
}

caption_setters!(EditInlineText);
into_future!(EditInlineText, ());

#[cfg(test)]
pub(super) mod tests {
    use crate::Client;
    use crate::raw::{Identifiable, functions};
    use crate::types::InlineMessageId;

    pub(in crate::methods::messages) fn id() -> InlineMessageId {
        let id = crate::raw::types::InputBotInlineMessageID64 { dc_id: 2, owner_id: 5, id: 6, access_hash: 7 };
        InlineMessageId(crate::raw::base::InputBotInlineMessageID::InputBotInlineMessageID64(Box::new(id)))
    }

    #[tokio::test]
    async fn inline_edit_on_behalf_wraps_business() {
        let (client, mut rx) = Client::recording_raw();
        let _ = client.edit_inline_text(id(), "hi").business_connection_id("conn").await;
        let body = rx.try_recv().unwrap();
        assert_eq!(
            u32::from_le_bytes(body[..4].try_into().unwrap()),
            <functions::InvokeWithBusinessConnection<functions::messages::EditInlineBotMessage> as Identifiable>::CONSTRUCTOR_ID
        );
        // The connection id is a TL string: length byte, then the bytes.
        assert!(body.windows(5).any(|w| w == [4, b'c', b'o', b'n', b'n']), "the connection id isn't in the request");
    }
}
