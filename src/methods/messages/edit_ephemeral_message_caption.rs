use crate::Client;
use crate::methods::EditEphemeralMessage;
use crate::types::{MessageText, PeerRef, Text};

impl Client {
    /// Replaces the caption of an ephemeral message that `receiver_user_id` sees.
    ///
    /// Awaiting the [`EditEphemeralMessage`] returns the edited
    /// [`EphemeralMessage`](crate::types::EphemeralMessage).
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.edit_ephemeral_message_caption("me", 123456789, 10, "Hello").await?;
    /// # Ok(()) }
    /// ```
    pub fn edit_ephemeral_message_caption(
        &self,
        chat_id: impl Into<PeerRef>,
        receiver_user_id: impl Into<PeerRef>,
        ephemeral_message_id: i32,
        caption: impl Into<Text>,
    ) -> EditEphemeralMessage<'_> {
        EditEphemeralMessage::new(self, chat_id.into(), receiver_user_id.into(), ephemeral_message_id)
            .text(MessageText::Text(caption.into()))
    }
}
