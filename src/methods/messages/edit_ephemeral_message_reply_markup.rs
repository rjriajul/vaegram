use crate::Client;
use crate::methods::EditEphemeralMessage;
use crate::types::PeerRef;

impl Client {
    /// Replaces the inline keyboard of an ephemeral message that `receiver_user_id` sees.
    ///
    /// Without `.reply_markup(…)` on the returned builder the edit sends no keyboard. Awaiting the request
    /// returns the edited [`EphemeralMessage`](crate::types::EphemeralMessage).
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.edit_ephemeral_message_reply_markup("me", 123456789, 10).await?;
    /// # Ok(()) }
    /// ```
    pub fn edit_ephemeral_message_reply_markup(
        &self,
        chat_id: impl Into<PeerRef>,
        receiver_user_id: impl Into<PeerRef>,
        ephemeral_message_id: i32,
    ) -> EditEphemeralMessage<'_> {
        EditEphemeralMessage::new(self, chat_id.into(), receiver_user_id.into(), ephemeral_message_id)
    }
}
