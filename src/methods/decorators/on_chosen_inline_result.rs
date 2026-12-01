use std::future::Future;

use crate::Client;
use crate::errors::Result;
use crate::filters::Filter;
use crate::handlers::{HandlerRef, UpdateKind, callback};
use crate::types::ChosenInlineResult;

impl Client {
    /// Registers a handler for inline results picked by a user that pass `filter`.
    ///
    /// Returns a [`HandlerRef`] that sets the handler's group, makes it stop later groups, or gives its id.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.on_chosen_inline_result(vaegram::filters::all(), |update| async move { let _ = update; Ok(()) });
    /// # Ok(()) }
    /// ```
    pub fn on_chosen_inline_result<F, Fut, T>(&self, filter: Filter<ChosenInlineResult>, f: F) -> HandlerRef<'_>
    where
        F: Fn(ChosenInlineResult) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        self.register(UpdateKind::ChosenInlineResult, |r, id| r.chosen_inline_result.push(id, filter, callback(f)))
    }
}
