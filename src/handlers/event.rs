use std::any::Any;
use std::pin::Pin;
use std::sync::Arc;

use super::{Callback, HandlerError, Routed, UpdateKind};
use crate::Client;
use crate::client::Me;
use crate::errors::Error;
use crate::filters::{Facts, Inspect};

/// An update on its way to the handlers, whatever its type.
pub(crate) type Item = Box<dyn Event>;

/// What the dispatcher needs of an update, so that the walk over the routes is compiled once and not for each type of
/// update. Every [`Routed`] type is one; only the callbacks at the ends of the walk know which.
pub(crate) trait Event: Send + Sync + 'static {
    /// The client that received the update.
    fn origin(&self) -> &Client;
    /// What filters see of it.
    fn view<'a>(&'a self, me: &'a Me) -> Facts<'a>;
    fn about(&self) -> About;
    /// Whether [`fetch`](Self::fetch) has anything to do.
    fn wants_fetch(&self) -> bool;
    /// [`Routed::prepare`].
    fn fetch(self: Box<Self>) -> Pin<Box<dyn Future<Output = Item> + Send>>;
    fn copy(&self) -> Item;
    fn as_any(&self) -> &(dyn Any + Send + Sync);
    fn as_any_mut(&mut self) -> &mut (dyn Any + Send + Sync);
    fn into_any(self: Box<Self>) -> Box<dyn Any + Send + Sync>;
}

impl<T: Routed> Event for T {
    fn origin(&self) -> &Client {
        Inspect::client(self)
    }

    fn view<'a>(&'a self, me: &'a Me) -> Facts<'a> {
        Inspect::facts(self, me)
    }

    fn about(&self) -> About {
        About {
            chat_id: self.chat_id(),
            message_id: self.message_id(),
            user_id: self.user_id(),
            query_id: self.query_id(),
            order_key: self.order_key(),
        }
    }

    fn wants_fetch(&self) -> bool {
        self.wants_prepare()
    }

    fn fetch(self: Box<Self>) -> Pin<Box<dyn Future<Output = Item> + Send>> {
        Box::pin(async move { Box::new((*self).prepare().await) as Item })
    }

    fn copy(&self) -> Item {
        Box::new(self.clone())
    }

    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }

    fn as_any_mut(&mut self) -> &mut (dyn Any + Send + Sync) {
        self
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any + Send + Sync> {
        self
    }
}

/// Where an update belongs: the ids [`HandlerError`] names it by, and [`Routed::order_key`].
#[derive(Clone, Copy)]
pub(crate) struct About {
    pub(crate) chat_id: Option<i64>,
    pub(crate) message_id: Option<i32>,
    pub(crate) user_id: Option<i64>,
    pub(crate) query_id: Option<i64>,
    pub(crate) order_key: Option<i64>,
}

impl About {
    /// A failure of a handler of `kind` on the update.
    pub(crate) fn failed(self, kind: UpdateKind, error: Error) -> HandlerError {
        let About { chat_id, message_id, user_id, query_id, .. } = self;
        HandlerError { kind, chat_id, message_id, user_id, query_id, error }
    }
}

/// `callback` for the walk, which only ever hands it the type of update it was registered for.
pub(crate) fn erased<T: 'static>(callback: Callback<T>) -> Callback<Item> {
    Arc::new(move |item: Item| callback(opened(item)))
}

/// The update itself, out of its box.
pub(crate) fn opened<T: 'static>(item: Item) -> T {
    let item = item.into_any().downcast::<T>();
    *item.unwrap_or_else(|_| unreachable!("the routes of one kind all hold the same type"))
}
