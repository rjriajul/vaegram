use crate::Client;
use crate::errors::{Error, Result};
use crate::methods::accepted;
use crate::raw::functions;
use crate::types::{InlineKeyboardMarkup, InlineMessageId};

#[must_use = "a request does nothing until it is awaited"]
/// Request built by [`Client::edit_inline_reply_markup`].
pub struct EditInlineReplyMarkup<'a> {
    client: &'a Client,
    inline_message_id: InlineMessageId,
    reply_markup: Option<InlineKeyboardMarkup>,
    business_connection_id: Option<String>,
}

impl Client {
    /// Replaces the inline keyboard of an inline message. `None` removes the keyboard.
    ///
    /// An inline message id the Bot API layer couldn't decode makes awaiting return `Error::InvalidArgument`
    /// without sending anything.
    ///
    /// ```no_run
    /// # async fn f(
    /// #     client: &vaegram::Client,
    /// #     inline_message_id: vaegram::types::InlineMessageId,
    /// # ) -> vaegram::Result<()> {
    /// client.edit_inline_reply_markup(inline_message_id, None).await?;
    /// # Ok(()) }
    /// ```
    pub fn edit_inline_reply_markup(
        &self,
        inline_message_id: InlineMessageId,
        reply_markup: Option<InlineKeyboardMarkup>,
    ) -> EditInlineReplyMarkup<'_> {
        EditInlineReplyMarkup { client: self, inline_message_id, reply_markup, business_connection_id: None }
    }
}

impl EditInlineReplyMarkup<'_> {
    /// Edits a message sent through a business connection.
    /// Without it the edit is sent as the account itself.
    pub fn business_connection_id(mut self, id: impl Into<String>) -> Self {
        self.business_connection_id = Some(id.into());
        self
    }

    async fn send(self) -> Result<()> {
        if let Some(markup) = &self.reply_markup {
            markup.validate()?;
        }
        if self.inline_message_id.is_placeholder() {
            return Err(Error::InvalidArgument("the Bot API sent an inline message id this layer can't decode"));
        }
        let dc_id = self.inline_message_id.dc_id();
        let request = functions::messages::EditInlineBotMessage {
            no_webpage: false,
            invert_media: false,
            transcribed: false,
            id: self.inline_message_id.0,
            message: None,
            transcription_timestamps: None,
            media: None,
            reply_markup: InlineKeyboardMarkup::write_option(self.reply_markup.as_ref(), self.client).await?,
            entities: None,
            rich_message: None,
        };
        accepted(self.client.invoke_inline_on_behalf(dc_id, self.business_connection_id, request).await?)
    }
}

into_future!(EditInlineReplyMarkup, ());
