use std::future::Future;

use crate::Client;
use crate::errors::Result;
use crate::filters::Filter;
use crate::handlers::{HandlerRef, UpdateKind, callback};
use crate::types::BotSubscriptionUpdated;

impl Client {
    /// Registers a handler for changes to Star subscriptions to the bot that pass `filter`.
    ///
    /// Returns a [`HandlerRef`] that sets the handler's group, makes it stop later groups, or gives its id.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.on_bot_subscription_updated(vaegram::filters::all(), |update| async move { let _ = update; Ok(()) });
    /// # Ok(()) }
    /// ```
    pub fn on_bot_subscription_updated<F, Fut, T>(&self, filter: Filter<BotSubscriptionUpdated>, f: F) -> HandlerRef<'_>
    where
        F: Fn(BotSubscriptionUpdated) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        self.register(UpdateKind::BotSubscriptionUpdated, |r, id| {
            r.bot_subscription_updated.push(id, filter, callback(f))
        })
    }
}
