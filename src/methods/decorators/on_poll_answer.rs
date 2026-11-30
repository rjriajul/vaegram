use std::future::Future;

use crate::Client;
use crate::errors::Result;
use crate::filters::Filter;
use crate::handlers::{HandlerRef, UpdateKind, callback};
use crate::types::PollAnswer;

impl Client {
    /// Registers a handler for votes in a poll that pass `filter`.
    ///
    /// Returns a [`HandlerRef`] that sets the handler's group, makes it stop later groups, or gives its id.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.on_poll_answer(vaegram::filters::all(), |update| async move { let _ = update; Ok(()) });
    /// # Ok(()) }
    /// ```
    pub fn on_poll_answer<F, Fut, T>(&self, filter: Filter<PollAnswer>, f: F) -> HandlerRef<'_>
    where
        F: Fn(PollAnswer) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        self.register(UpdateKind::PollAnswer, |r, id| r.poll_answer.push(id, filter, callback(f)))
    }
}
