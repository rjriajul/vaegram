use std::future::Future;

use crate::Client;
use crate::errors::Result;
use crate::filters::Filter;
use crate::handlers::{HandlerRef, UpdateKind, callback};
use crate::types::MessageReactionUpdated;

impl Client {
    /// Bots receive these only for chats where they're admins.
    ///
    /// Returns a [`HandlerRef`].
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.on_message_reaction(vaegram::filters::all(), |update| async move { let _ = update; Ok(()) });
    /// # Ok(()) }
    /// ```
    pub fn on_message_reaction<F, Fut, T>(&self, filter: Filter<MessageReactionUpdated>, f: F) -> HandlerRef<'_>
    where
        F: Fn(MessageReactionUpdated) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        self.register(UpdateKind::MessageReaction, |r, id| r.message_reaction.push(id, filter, callback(f)))
    }
}
