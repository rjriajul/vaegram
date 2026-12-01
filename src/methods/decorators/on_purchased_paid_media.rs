use std::future::Future;

use crate::Client;
use crate::errors::Result;
use crate::filters::Filter;
use crate::handlers::{HandlerRef, UpdateKind, callback};
use crate::types::PurchasedPaidMedia;

impl Client {
    /// Registers a handler for purchases of paid media that pass `filter`.
    ///
    /// Returns a [`HandlerRef`] that sets the handler's group, makes it stop later groups, or gives its id.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.on_purchased_paid_media(vaegram::filters::all(), |update| async move { let _ = update; Ok(()) });
    /// # Ok(()) }
    /// ```
    pub fn on_purchased_paid_media<F, Fut, T>(&self, filter: Filter<PurchasedPaidMedia>, f: F) -> HandlerRef<'_>
    where
        F: Fn(PurchasedPaidMedia) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        self.register(UpdateKind::PurchasedPaidMedia, |r, id| r.purchased_paid_media.push(id, filter, callback(f)))
    }
}
