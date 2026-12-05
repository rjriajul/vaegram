use super::edit_message_text::edit_request;
use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::{InputChecklist, Message, PeerRef, ReplyMarkup};

#[must_use = "a request does nothing until it is awaited"]
/// Request built by [`Client::edit_message_checklist`]. Awaiting it returns the edited [`Message`].
pub struct EditMessageChecklist<'a> {
    client: &'a Client,
    chat_id: PeerRef,
    message_id: i32,
    checklist: InputChecklist,
    reply_markup: Option<ReplyMarkup>,
    business_connection_id: Option<String>,
}

impl Client {
    /// Replaces the checklist in `message_id` and returns the edited [`Message`].
    ///
    /// The whole checklist is replaced. `InputChecklist::from(checklist)` keeps the formatting of an existing one.
    ///
    /// ```no_run
    /// # async fn f(
    /// #     client: &vaegram::Client,
    /// #     checklist: vaegram::types::InputChecklist,
    /// # ) -> vaegram::Result<()> {
    /// let _ = client.edit_message_checklist("me", 10, checklist).await?;
    /// # Ok(()) }
    /// ```
    pub fn edit_message_checklist(
        &self,
        chat_id: impl Into<PeerRef>,
        message_id: i32,
        checklist: InputChecklist,
    ) -> EditMessageChecklist<'_> {
        EditMessageChecklist {
            client: self,
            chat_id: chat_id.into(),
            message_id,
            checklist,
            reply_markup: None,
            business_connection_id: None,
        }
    }
}

impl EditMessageChecklist<'_> {
    /// Attaches an inline keyboard to the message.
    /// No keyboard is attached unless this is called.
    pub fn reply_markup(mut self, markup: impl Into<ReplyMarkup>) -> Self {
        self.reply_markup = Some(markup.into());
        self
    }

    /// Edits on behalf of this business connection.
    /// Without it the edit is sent as the account itself.
    pub fn business_connection_id(mut self, id: impl Into<String>) -> Self {
        self.business_connection_id = Some(id.into());
        self
    }

    async fn send(self) -> Result<Message> {
        ReplyMarkup::validate_option(self.reply_markup.as_ref())?;
        let client = self.client;
        let (chat_id, peer) = client.resolve(&self.chat_id).await?;
        let request = functions::messages::EditMessage {
            media: Some(self.checklist.write(client).await?),
            reply_markup: ReplyMarkup::write_option(self.reply_markup.as_ref(), self.client).await?,
            ..edit_request(peer, self.message_id)
        };
        let business = self.business_connection_id.as_deref();
        let (updates, _) = client.invoke_business_for_chat(chat_id, false, business, request).await?;
        Message::from_updates(client, updates, Message::request(chat_id, String::new(), None))
    }
}

into_future!(EditMessageChecklist, Message);

impl crate::methods::OnBehalf for EditMessageChecklist<'_> {
    fn business_connection(&mut self) -> &mut Option<String> {
        &mut self.business_connection_id
    }
}

#[cfg(test)]
mod tests {
    use super::super::edit_message_text::edit_request;
    use crate::Client;
    use crate::raw::{Serializable, base, functions};
    use crate::types::InputChecklist;

    #[tokio::test]
    async fn replaces_the_checklist_media() {
        let (client, mut rx) = Client::recording_raw();
        let checklist = InputChecklist::new("Trip").task(1, "Tickets").others_can_mark_tasks_as_done();
        assert!(client.edit_message_checklist("me", 5, checklist.clone()).await.is_err());
        let body = rx.try_recv().expect("no request sent");
        let expected = functions::messages::EditMessage {
            media: Some(checklist.write(&client).await.unwrap()),
            ..edit_request(base::InputPeer::InputPeerSelf, 5)
        };
        assert_eq!(body, expected.to_bytes());
        let base::InputMedia::InputMediaTodo(media) = expected.media.unwrap() else { panic!("not a checklist") };
        let base::TodoList::TodoList(todo) = media.todo;
        assert_eq!((todo.others_can_append, todo.others_can_complete, todo.list.len()), (false, true, 1));
    }
}
