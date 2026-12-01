use crate::Client;
use crate::conversation::ConversationUpdate;
use crate::errors::Result;

impl Client {
    /// Starts the conversation `name` with `update` (usually the one a handler got) and returns at once: the
    /// conversation runs on a task of its own, so the handler finishes and frees its slot.
    ///
    /// Its listeners start before this returns, so nothing the user sends from here on is missed. Fails with
    /// `Error::Conversation` holding a [`ConversationError`](crate::conversation::ConversationError): `NotRegistered`,
    /// `WrongUpdate` when the conversation starts with the other update kind, `NoKey` when `update` lacks the chat
    /// or user its scope keys by, is a press under a topic scope or came through a business connection, and `Busy`
    /// when a conversation already runs for the same chat or user, a chat-wide one counting for each member of its
    /// chat, and they aren't both parallel. Fails with `Error::ListenerStopped` between runs and
    /// `Error::ListenerLimitReached` past `max_listeners`.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client, message: vaegram::types::Message) -> vaegram::Result<()> {
    /// client.enter_conversation("signup", message)?;
    /// # Ok(()) }
    /// ```
    pub fn enter_conversation<T: ConversationUpdate>(&self, name: &str, update: T) -> Result<()> {
        self.0.conversations.enter(self, name, update)
    }
}
