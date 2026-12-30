use super::edit_inline_text::EditInlineText;
use crate::Client;
use crate::types::{InlineMessageId, MessageText, Text};

impl Client {
    /// Replaces the caption of an inline message.
    ///
    /// An empty caption removes it. An inline message id the Bot API layer couldn't decode is refused like
    /// [`edit_inline_text`](Client::edit_inline_text).
    ///
    /// ```no_run
    /// # async fn f(
    /// #     client: &vaegram::Client,
    /// #     inline_message_id: vaegram::types::InlineMessageId,
    /// # ) -> vaegram::Result<()> {
    /// client.edit_inline_caption(inline_message_id, "Hello").await?;
    /// # Ok(()) }
    /// ```
    pub fn edit_inline_caption(
        &self,
        inline_message_id: InlineMessageId,
        caption: impl Into<Text>,
    ) -> EditInlineText<'_> {
        self.edit_inline_text(inline_message_id, MessageText::Text(caption.into())).without_client_default()
    }
}

#[cfg(test)]
mod tests {
    use super::super::edit_inline_text::tests::id;
    use crate::Client;
    use crate::raw::functions::messages::EditInlineBotMessage;
    use crate::raw::{Serializable, base, types};

    #[tokio::test]
    async fn a_client_default_leaves_inline_captions_alone() {
        let default = crate::types::LinkPreviewOptions::new().show_above_text(true);
        let (client, mut rx) = Client::recording_raw();
        client.set_link_preview_options(Some(default));
        let _ = client.edit_inline_caption(id(), "new").await;
        let body = rx.try_recv().unwrap();
        assert_eq!(u32::from_le_bytes(body[4..8].try_into().unwrap()) >> 16 & 1, 0);
    }

    #[tokio::test]
    async fn inline_caption_edits_message_only() {
        let (client, mut rx) = Client::recording_raw();
        let _ = client.edit_inline_caption(id(), "new").show_caption_above_media().await;
        let msg = types::InputBotInlineMessageID64 { dc_id: 2, owner_id: 5, id: 6, access_hash: 7 };
        let expected = EditInlineBotMessage {
            no_webpage: false,
            invert_media: true,
            transcribed: false,
            id: base::InputBotInlineMessageID::InputBotInlineMessageID64(Box::new(msg)),
            message: Some("new".into()),
            transcription_timestamps: None,
            media: None,
            reply_markup: None,
            entities: None,
            rich_message: None,
        };
        assert_eq!(rx.try_recv().unwrap(), expected.to_bytes());
    }
}
