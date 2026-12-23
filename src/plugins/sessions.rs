//! Sessions: data of your own kept for each user, each chat, or each user in a chat, read before a handler runs and
//! saved after it.
//!
//! ```no_run
//! use vaegram::dialogue::DialogueMemoryStorage;
//! use vaegram::plugins::{Session, Sessions};
//! use vaegram::prelude::*;
//!
//! #[derive(Clone, Default)]
//! struct Settings {
//!     pizzas: u32,
//! }
//!
//! async fn pizza(msg: Message, Dep(settings): Dep<Session<Settings>>) -> Result<()> {
//!     settings.update(|settings| settings.pizzas += 1);
//!     msg.reply(format!("{} pizzas", settings.get().pizzas)).await?;
//!     Ok(())
//! }
//!
//! # fn f(client: &Client) -> Result<()> {
//! client.plugin(Sessions::<Settings>::per_user(DialogueMemoryStorage::new()))?;
//! let mut router = Router::new();
//! router.message().handle(filters::command("pizza"), pizza);
//! client.include_router(router);
//! # Ok(()) }
//! ```
//!
//! The data lives in a [`DialogueStorage`], the kind dialogues use. With
//! [`DialogueMemoryStorage`](crate::dialogue::DialogueMemoryStorage) a restart loses it; `JsonFileStorage` (feature
//! `dialogue-json`) or a storage of your own keeps it.
//!
//! # When it is read and saved
//!
//! The session is read once for each update a handler takes, whether or not that handler uses it. An update no handler
//! wants reads nothing, except where a router with a middleware of its own, or a filter that needs the whole update,
//! decides only after the read. Another plugin's `outer_middleware` runs before the read, so what it keeps reads
//! nothing either, and it gets no session.
//!
//! What the handlers changed is written once, after they all returned, and also when one of them returned an error.
//! Nothing is written when nothing changed, or when a handler panicked or was cancelled by
//! [`stop_with_timeout`](crate::Client::stop_with_timeout). When both a handler and the write fail, the handler's
//! error is the one reported. When the storage can't be read, no handler gets the update and `on_error` gets
//! the storage's error.
//!
//! # One update at a time
//!
//! From the read to the write the session is locked, so two quick updates of one user (or chat) run one after the
//! other and neither loses the other's change. Filters are asked before that, while the update before may still be at
//! work. An update that waits for its turn holds none of the
//! `max_concurrent_handlers` slots, so others go on meanwhile. With [`Sessions::per_chat`] a slow handler therefore
//! delays the whole chat, and a handler that waits in [`Client::ask`](crate::Client::ask) or `listen` keeps the
//! session until it returns. The answer it waits for still reaches it, but the same user's next command waits, a
//! `/cancel` among them: do long work in a task of its own and return.
//!
//! # Updates without a session
//!
//! An update that lacks the user or the chat the session is kept for goes on without one: an inline query has no chat,
//! for example. A handler that takes `Dep<Session<S>>` fails on it with
//! [`Error::MissingDependency`](crate::Error::MissingDependency); take `Option<Dep<Session<S>>>` where that can happen.
//! `on_unhandled_update` handlers and raw handlers never get one.

use std::any::type_name;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use super::{Plugin, Setup};
use crate::dialogue::{DialogueKey, DialogueRecord, DialogueStorage, KeyLocks, Scope, sender};
use crate::errors::Result;
use crate::handlers::{Next, UpdateContext};
use crate::types::DeletedBusinessMessages;

/// Gives handlers a [`Session<S>`]: data of type `S` kept per user, per chat, or per user in a chat, read before the
/// handlers of an update and saved after them. Updates of one session are handled one at a time.
///
/// ```no_run
/// use vaegram::dialogue::DialogueMemoryStorage;
/// use vaegram::plugins::Sessions;
/// use vaegram::prelude::*;
///
/// #[derive(Clone, Default)]
/// struct Settings {
///     muted: bool,
/// }
///
/// # fn f(client: &Client) -> Result<()> {
/// client.plugin(Sessions::<Settings>::per_chat(DialogueMemoryStorage::new()))?;
/// # Ok(()) }
/// ```
///
/// `S::default()` is what a user or chat starts with. A client takes one `Sessions` for each type `S`, so data of two
/// kinds needs two types.
///
/// Updates that come through a business connection have sessions of their own, apart from the bot's own chat with the
/// same user.
#[must_use = "add it with client.plugin(..)"]
pub struct Sessions<S> {
    name: String,
    namespace: Arc<str>,
    storage: Arc<dyn DialogueStorage<S>>,
    scope: Scope,
    timeout: Option<Duration>,
    locks: KeyLocks,
}

impl<S: Clone + Default + Send + Sync + 'static> Sessions<S> {
    /// One session for each user, the same one in every chat.
    pub fn per_user(storage: impl DialogueStorage<S>) -> Self {
        Sessions::new(storage, Scope::User)
    }

    /// One session for each chat, shared by everyone in it.
    pub fn per_chat(storage: impl DialogueStorage<S>) -> Self {
        Sessions::new(storage, Scope::Chat)
    }

    /// One session for each user in each chat. A message sent on behalf of a chat (an anonymous admin, a channel)
    /// counts as that chat's, here and with [`per_user`](Self::per_user).
    pub fn per_user_in_chat(storage: impl DialogueStorage<S>) -> Self {
        Sessions::new(storage, Scope::UserInChat)
    }

    fn new(storage: impl DialogueStorage<S>, scope: Scope) -> Self {
        let state = type_name::<S>();
        Sessions {
            name: format!("sessions:{state}"),
            namespace: state.into(),
            storage: Arc::new(storage),
            scope,
            timeout: None,
            locks: KeyLocks::default(),
        }
    }

    /// Names the data in the storage, in place of the full name of the type `S`. Set it when the storage outlives the
    /// process: by default, moving or renaming the type leaves the data saved before behind. Everything that shares a
    /// storage, dialogues included, needs a namespace of its own.
    pub fn namespace(mut self, namespace: impl Into<Arc<str>>) -> Self {
        self.namespace = namespace.into();
        self
    }

    /// Ends a session `timeout` after it last changed: the next update starts from `S::default()`, as after
    /// [`Session::clear`]. Without it, a session stays until it is cleared.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// The key of the session `ctx` belongs to, or `None` when it lacks the chat or the user the scope needs.
    fn key(&self, ctx: &UpdateContext) -> Option<DialogueKey> {
        let (user, business) = if let Some(message) = ctx.message() {
            (sender(message), message.business_connection_id.as_deref())
        } else if let Some(query) = ctx.callback_query() {
            (ctx.user_id(), query.business_connection_id())
        } else {
            let deleted = ctx.event::<DeletedBusinessMessages>();
            (ctx.user_id(), deleted.map(|deleted| deleted.business_connection_id.as_str()))
        };
        self.scope.key(&self.namespace, ctx.chat_id(), user, None, business)
    }

    /// Loads the session under `key`; one that timed out is removed and starts over.
    async fn open(&self, key: DialogueKey) -> Result<Session<S>> {
        let state = match self.storage.get(&key).await? {
            Some(record) if record.is_expired(SystemTime::now()) => {
                self.storage.remove(&key).await?;
                S::default()
            }
            Some(record) => record.state,
            None => S::default(),
        };
        Ok(Session(Arc::new(Shared { key, inner: Mutex::new(Inner { state, change: Change::None }) })))
    }

    /// Writes what the handlers changed, if anything, with a fresh expiry.
    async fn save(&self, session: &Session<S>) -> Result<()> {
        let state = {
            let inner = session.lock();
            match inner.change {
                Change::None => return Ok(()),
                Change::Set => Some(inner.state.clone()),
                Change::Cleared => None,
            }
        };
        match state {
            Some(state) => {
                let expires_at = self.timeout.and_then(|timeout| SystemTime::now().checked_add(timeout));
                let record = DialogueRecord::new(state).with_expiry(expires_at);
                self.storage.set(session.key(), record).await?;
            }
            None => self.storage.remove(session.key()).await?,
        }
        Ok(())
    }
}

impl<S: Clone + Default + Send + Sync + 'static> Plugin for Sessions<S> {
    fn name(&self) -> &str {
        &self.name
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        let sessions = Arc::new(self);
        setup.around_handlers(move |ctx: UpdateContext, next: Next| run(Arc::clone(&sessions), ctx, next));
        Ok(())
    }
}

impl<S> fmt::Debug for Sessions<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sessions")
            .field("namespace", &self.namespace)
            .field("scope", &self.scope)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// Loads the session of the update's key, provides it, and writes it after the handlers.
async fn run<S>(sessions: Arc<Sessions<S>>, mut ctx: UpdateContext, next: Next) -> Result<()>
where
    S: Clone + Default + Send + Sync + 'static,
{
    let Some(key) = sessions.key(&ctx) else { return next.run(ctx).await };
    let lock = sessions.locks.get(&key);
    // Waiting for the session's turn, the task hands its handler slot back, so a burst on one session can't hold
    // every slot while other chats wait.
    let _turn = crate::dispatcher::without_slot(lock.lock()).await;
    let session = sessions.open(key).await?;
    ctx.provide(session.clone());
    let result = next.run(ctx).await;
    // A change is kept even when a handler failed: losing a `set` because the reply after it failed helps nobody.
    let saved = sessions.save(&session).await;
    result.and(saved)
}

/// The session of the update a handler runs for, taken as [`Dep<Session<S>>`](crate::handlers::Dep) once
/// [`Sessions`] is installed: read it with [`get`](Self::get), change it with [`set`](Self::set) or
/// [`update`](Self::update), end it with [`clear`](Self::clear).
///
/// Changes are saved after the handlers returned, so one made later, by a task a handler left running, is lost. Clones
/// share the session.
pub struct Session<S>(Arc<Shared<S>>);

struct Shared<S> {
    key: DialogueKey,
    inner: Mutex<Inner<S>>,
}

struct Inner<S> {
    state: S,
    change: Change,
}

/// What the handlers did to a session, for the write after them.
#[derive(Clone, Copy)]
enum Change {
    None,
    Set,
    Cleared,
}

impl<S> Clone for Session<S> {
    fn clone(&self) -> Self {
        Session(Arc::clone(&self.0))
    }
}

impl<S> Session<S> {
    fn lock(&self) -> MutexGuard<'_, Inner<S>> {
        self.0.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The key the session is saved under, to find it in the storage outside a handler.
    pub fn key(&self) -> &DialogueKey {
        &self.0.key
    }
}

impl<S: Clone + Default> Session<S> {
    /// A copy of the data as it is now, changes made earlier in this update included.
    pub fn get(&self) -> S {
        self.lock().state.clone()
    }

    /// Replaces the data.
    pub fn set(&self, state: S) {
        *self.lock() = Inner { state, change: Change::Set };
    }

    /// Changes the data with `f`. The session isn't locked while `f` runs, so `f` may read it with
    /// [`get`](Self::get).
    pub fn update(&self, f: impl FnOnce(&mut S)) {
        let mut state = self.get();
        f(&mut state);
        self.set(state);
    }

    /// Ends the session: its data is removed from the storage, and it reads as `S::default()` from here on.
    pub fn clear(&self) {
        let state = S::default();
        *self.lock() = Inner { state, change: Change::Cleared };
    }
}

impl<S: fmt::Debug> fmt::Debug for Session<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session").field("key", self.key()).field("state", &self.lock().state).finish()
    }
}
