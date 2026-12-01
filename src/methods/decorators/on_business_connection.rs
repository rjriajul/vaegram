use std::future::Future;

use crate::Client;
use crate::errors::Result;
use crate::filters::Filter;
use crate::handlers::{HandlerRef, UpdateKind, callback};
use crate::types::BusinessConnection;

impl Client {
    /// Registers a handler for changes to a business connection of the bot that pass `filter`.
    ///
    /// Returns a [`HandlerRef`] that sets the handler's group, makes it stop later groups, or gives its id.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.on_business_connection(vaegram::filters::all(), |update| async move { let _ = update; Ok(()) });
    /// # Ok(()) }
    /// ```
    pub fn on_business_connection<F, Fut, T>(&self, filter: Filter<BusinessConnection>, f: F) -> HandlerRef<'_>
    where
        F: Fn(BusinessConnection) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        self.register(UpdateKind::BusinessConnection, |r, id| r.business_connection.push(id, filter, callback(f)))
    }
}
