use std::future::Future;

use crate::Client;
use crate::errors::Result;
use crate::filters::Filter;
use crate::handlers::{HandlerRef, UpdateKind, callback};
use crate::types::ChatBoostRemoved;

impl Client {
    /// Registers a handler for boosts removed from a chat that pass `filter`.
    ///
    /// Returns a [`HandlerRef`] that sets the handler's group, makes it stop later groups, or gives its id.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.on_removed_chat_boost(vaegram::filters::all(), |update| async move { let _ = update; Ok(()) });
    /// # Ok(()) }
    /// ```
    pub fn on_removed_chat_boost<F, Fut, T>(&self, filter: Filter<ChatBoostRemoved>, f: F) -> HandlerRef<'_>
    where
        F: Fn(ChatBoostRemoved) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        self.register(UpdateKind::RemovedChatBoost, |r, id| r.removed_chat_boost.push(id, filter, callback(f)))
    }
}
