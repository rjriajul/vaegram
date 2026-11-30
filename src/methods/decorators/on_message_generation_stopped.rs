use std::future::Future;

use crate::Client;
use crate::errors::Result;
use crate::filters::Filter;
use crate::handlers::{HandlerRef, UpdateKind, callback};
use crate::types::MessageGenerationStopped;

impl Client {
    /// Registers a handler for stopped streamed message drafts that pass `filter`.
    ///
    /// Returns a [`HandlerRef`] that sets the handler's group, makes it stop later groups, or gives its id.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.on_message_generation_stopped(vaegram::filters::all(), |update| async move { let _ = update; Ok(()) });
    /// # Ok(()) }
    /// ```
    pub fn on_message_generation_stopped<F, Fut, T>(
        &self,
        filter: Filter<MessageGenerationStopped>,
        f: F,
    ) -> HandlerRef<'_>
    where
        F: Fn(MessageGenerationStopped) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let kind = UpdateKind::MessageGenerationStopped;
        self.register(kind, |r, id| r.message_generation_stopped.push(id, filter, callback(f)))
    }
}
