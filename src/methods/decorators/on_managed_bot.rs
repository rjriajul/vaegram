use std::future::Future;

use crate::Client;
use crate::errors::Result;
use crate::filters::Filter;
use crate::handlers::{HandlerRef, UpdateKind, callback};
use crate::types::ManagedBotUpdated;

impl Client {
    /// Registers a handler for updates to managed bots that pass `filter`.
    ///
    /// Returns a [`HandlerRef`] that sets the handler's group, makes it stop later groups, or gives its id.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.on_managed_bot(vaegram::filters::all(), |update| async move { let _ = update; Ok(()) });
    /// # Ok(()) }
    /// ```
    pub fn on_managed_bot<F, Fut, T>(&self, filter: Filter<ManagedBotUpdated>, f: F) -> HandlerRef<'_>
    where
        F: Fn(ManagedBotUpdated) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        self.register(UpdateKind::ManagedBot, |r, id| r.managed_bot.push(id, filter, callback(f)))
    }
}
