use crate::Client;
use crate::methods::EditMessageText;
use crate::types::{MessageText, PeerRef, Text};

impl Client {
    /// Replaces the caption of `message_id` and returns the edited [`Message`](crate::types::Message).
    ///
    /// An empty caption removes it.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.edit_message_caption("me", 10, "Hello").await?;
    /// # Ok(()) }
    /// ```
    pub fn edit_message_caption(
        &self,
        chat_id: impl Into<PeerRef>,
        message_id: i32,
        caption: impl Into<Text>,
    ) -> EditMessageText<'_> {
        self.edit_message_text(chat_id, message_id, MessageText::Text(caption.into())).without_client_default()
    }
}
