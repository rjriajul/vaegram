use crate::Client;
use crate::methods::EditEphemeralMessage;
use crate::types::{InputMedia, PeerRef};

impl Client {
    /// Replaces the media of an ephemeral message that `receiver_user_id` sees.
    ///
    /// The caption in `media` is sent with it. Awaiting the [`EditEphemeralMessage`] returns the edited
    /// [`EphemeralMessage`](crate::types::EphemeralMessage).
    ///
    /// ```no_run
    /// # async fn f(
    /// #     client: &vaegram::Client,
    /// #     media: vaegram::types::InputMedia<'_>,
    /// # ) -> vaegram::Result<()> {
    /// let _ = client.edit_ephemeral_message_media("me", 123456789, 10, media).await?;
    /// # Ok(()) }
    /// ```
    pub fn edit_ephemeral_message_media<'a>(
        &'a self,
        chat_id: impl Into<PeerRef>,
        receiver_user_id: impl Into<PeerRef>,
        ephemeral_message_id: i32,
        media: InputMedia<'a>,
    ) -> EditEphemeralMessage<'a> {
        EditEphemeralMessage::new(self, chat_id.into(), receiver_user_id.into(), ephemeral_message_id).media(media)
    }
}
