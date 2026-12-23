//! Plugins: ready-made features a bot adds in one line with [`Client::plugin`].
//!
//! A plugin is a value with a name and one [`install`](Plugin::install) function. In it the plugin asks its
//! [`Setup`] for what it needs: handlers of its own in a [`Router`], middleware around every handler of the bot,
//! values handlers take as [`Dep`](crate::handlers::Dep), start and stop hooks, background work, and a look at the
//! messages the client sends.
//!
//! A plugin runs with everything the bot can do: it reads its messages and sends as it. Add only plugins you trust.
//!
//! A busy bot gets many updates that no handler wants, and vaegram drops those before it parses them. Three hooks see
//! updates, and they cost differently:
//!
//! - [`Setup::gate`] looks at an update before it is parsed and lets it on or keeps it. The cheapest one: use it for
//!   limits, blocks and counters.
//! - [`Setup::around_handlers`] runs only for updates a handler takes. Use it to provide values or watch results.
//! - [`Setup::outer_middleware`] runs for every update of the kinds the bot handles, so each one is parsed and gets a
//!   task, wanted or not. Use it when neither of the others can do the job.
//!
//! Beta: the whole module may change in any release. Available with the `plugins` feature.
//!
//! ```no_run
//! use vaegram::handlers::{Next, UpdateContext};
//! use vaegram::plugins::{Plugin, Setup};
//! use vaegram::prelude::*;
//!
//! /// Keeps everyone but one user from the bot's handlers.
//! struct Only(i64);
//!
//! impl Plugin for Only {
//!     fn name(&self) -> &str {
//!         "only"
//!     }
//!
//!     fn install(self, setup: &mut Setup) -> Result<()> {
//!         let owner = self.0;
//!         setup.outer_middleware(move |ctx: UpdateContext, next: Next| async move {
//!             if ctx.user_id() == Some(owner) { next.run(ctx).await } else { Ok(()) }
//!         });
//!         Ok(())
//!     }
//! }
//!
//! # fn f(client: &Client) -> Result<()> {
//! client.plugin(Only(42))?;
//! # Ok(()) }
//! ```

pub mod admins;
pub mod albums;
pub mod auto_delete;
pub mod broadcast;
pub mod calls;
pub mod captcha;
pub mod error_reports;
pub mod flood_limit;
pub mod force_join;
pub mod i18n;
pub mod menus;
pub mod pager;
pub mod scheduler;
pub mod sessions;
pub mod suggest_command;

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::task::AbortHandle;

use crate::Client;
use crate::dispatcher::router::{Target, next_id, run_reported, run_reported_about};
use crate::enums::ClientEvent;
use crate::errors::{Error, Result};
use crate::filters::Filter;
use crate::handlers::{
    Callback, Data, GateFn, HandlerError, Make, Mw, Next, RawCallback, Registered, Router, UpdateContext, UpdateKind,
    callback, middleware,
};
use crate::methods::SendOptions;
use crate::session::{ErrorWatcher, Watcher};
use crate::types::{Message, RawUpdate, ReplyMarkup, Update};

pub use self::admins::{Admins, AdminsHandle};
pub use self::albums::{Album, Albums};
pub use self::auto_delete::{AutoDelete, AutoDeleteHandle};
pub use self::broadcast::{
    Broadcast, BroadcastDraft, BroadcastHandle, BroadcastJob, BroadcastProgress, BroadcastReport,
};
pub use self::calls::{Call, CallConnection, CallEnd, CallEvent, CallKey, CallReady, CallState, Calls, CallsHandle};
pub use self::captcha::Captcha;
pub use self::error_reports::ErrorReports;
pub use self::flood_limit::{FloodLimit, LimitInfo};
pub use self::force_join::{ForceJoin, RequiredChat};
pub use self::i18n::{I18n, Lang, Translation};
pub use self::menus::{Menu, MenuPress, Menus};
pub use self::pager::{Page, PageRequest, Pager, PagerHandle, SendPage};
pub use self::scheduler::{JobError, JobId, Jobs, Scheduler};
pub use self::sessions::{Session, Sessions};
pub use self::suggest_command::SuggestCommand;
pub use crate::handlers::{Gate, Glance};

/// The group of the first plugin's routers; each plugin after it gets the next one, all before the groups bots use.
const FIRST_GROUP: i32 = -1_000_000;

/// A feature to add to a bot with [`Client::plugin`]. The [module docs](self) have an example.
pub trait Plugin {
    /// What the plugin is called. A client takes one plugin of a name, so a plugin that can be added twice with
    /// different settings puts what tells them apart in it.
    fn name(&self) -> &str;

    /// Checks the plugin's settings and tells `setup` what to add. Nothing reaches the client until this returned
    /// `Ok`. It isn't async: work that waits, such as loading saved data, goes in [`Setup::on_start`].
    fn install(self, setup: &mut Setup) -> Result<()>;
}

type BeforeSend = Arc<dyn Fn(&mut SendDraft<'_>) + Send + Sync>;
type AfterSend = Arc<dyn Fn(&Message) + Send + Sync>;

/// What a client keeps of its plugins, next to what went into its routes.
#[derive(Default)]
pub(crate) struct Installed {
    names: Vec<String>,
    before_send: Vec<BeforeSend>,
    after_send: Vec<AfterSend>,
}

impl Installed {
    pub(crate) fn refuse_repeated(&self, name: &str) -> Result<()> {
        if self.names.iter().any(|installed| installed == name) {
            return Err(Error::InvalidArgument("a plugin with this name is already installed on the client"));
        }
        Ok(())
    }
}

struct Included {
    router: Router,
    group: Option<i32>,
    stop: bool,
}

/// What a plugin adds to the client, collected while [`Plugin::install`] runs.
pub struct Setup {
    client: Client,
    routers: Vec<Included>,
    gates: Vec<(Option<UpdateKind>, GateFn)>,
    middleware: Vec<(Option<UpdateKind>, Mw)>,
    wraps: Vec<Mw>,
    data: Data,
    hooks: Vec<(UpdateKind, Callback<Client>)>,
    unhandled: Vec<(Filter<Update>, Callback<Update>)>,
    raw: Vec<RawCallback>,
    events: Vec<Watcher>,
    errors: Vec<ErrorWatcher>,
    before_send: Vec<BeforeSend>,
    after_send: Vec<AfterSend>,
}

impl fmt::Debug for Setup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Setup").finish_non_exhaustive()
    }
}

impl Setup {
    pub(crate) fn new(client: Client) -> Self {
        Setup {
            client,
            routers: Vec::new(),
            gates: Vec::new(),
            middleware: Vec::new(),
            wraps: Vec::new(),
            data: Data::default(),
            hooks: Vec::new(),
            unhandled: Vec::new(),
            raw: Vec::new(),
            events: Vec::new(),
            errors: Vec::new(),
            before_send: Vec::new(),
            after_send: Vec::new(),
        }
    }

    /// The client the plugin is being added to. What is registered on it directly stays even when the plugin fails
    /// to install, so register through this `Setup`.
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Adds handlers of the plugin's own. They run before the bot's, in a group no other plugin shares, and the
    /// bot's handlers still get the update afterwards; [`IncludedRouter::stop`] keeps from them what the plugin took.
    /// An `Err` from one of them ends the update's way as any handler's does, so the bot's handlers don't get it.
    pub fn include_router(&mut self, router: Router) -> IncludedRouter<'_> {
        self.routers.push(Included { router, group: None, stop: false });
        // Just pushed, so there is a last one.
        IncludedRouter(self.routers.last_mut().unwrap_or_else(|| unreachable!("a router was just pushed")))
    }

    /// Asks `f` about every update of the kinds the client has a handler for, also one no handler's filter matches.
    /// [`Gate::pass`] lets it on, [`Gate::keep`] ends it there, [`Gate::answer`] ends it there with an answer, and
    /// [`Gate::check`] runs a middleware for it alone.
    ///
    /// The dispatcher asks it itself, in the order updates arrive, before it parses the update or starts a task, and
    /// before every middleware. So `f` must return at once and never block; a slow one holds up the whole bot. The
    /// first plugin installed is asked first, and after one keeps an update the others aren't asked. A panic in it
    /// keeps the update and goes to [`on_event`](Self::on_event).
    ///
    /// As with a middleware, `on_raw_update` handlers always run, and what `ask`, `listen` or a conversation took
    /// doesn't come here.
    ///
    /// ```no_run
    /// use std::collections::HashSet;
    ///
    /// use vaegram::plugins::{Gate, Glance, Plugin, Setup};
    /// use vaegram::prelude::*;
    ///
    /// struct Blocked(HashSet<i64>);
    ///
    /// impl Plugin for Blocked {
    ///     fn name(&self) -> &str {
    ///         "blocked"
    ///     }
    ///
    ///     fn install(self, setup: &mut Setup) -> Result<()> {
    ///         setup.gate(move |update: &mut Glance<'_>| match update.user_id() {
    ///             Some(user) if self.0.contains(&user) => Gate::keep(),
    ///             _ => Gate::pass(),
    ///         });
    ///         Ok(())
    ///     }
    /// }
    /// ```
    pub fn gate(&mut self, f: impl Fn(&mut Glance<'_>) -> Gate + Send + Sync + 'static) -> &mut Self {
        self.gates.push((None, Arc::new(f)));
        self
    }

    /// [`gate`](Self::gate) for one kind of update, which it is asked about even when the client has no handler for
    /// that kind. Raw and unhandled updates and the lifecycle hooks pass no gate: with one of those kinds, installing
    /// the plugin fails with `Error::InvalidArgument`.
    pub fn gate_for(
        &mut self,
        kind: UpdateKind,
        f: impl Fn(&mut Glance<'_>) -> Gate + Send + Sync + 'static,
    ) -> &mut Self {
        self.gates.push((Some(kind), Arc::new(f)));
        self
    }

    /// Adds a middleware that runs only when a handler takes the update, plugins' handlers included. It goes around
    /// all of that update's handlers at once, inside every [`outer_middleware`](Self::outer_middleware), and works as
    /// one otherwise: run [`Next`] to go on, or return without it to keep the update from them.
    ///
    /// An update no handler wants costs nothing here. A router with a middleware of its own, or with a filter that
    /// only the parsed update can answer, decides late: for an update that reaches one, this runs before it is known
    /// whether a handler in there takes it.
    pub fn around_handlers<F, Fut>(&mut self, f: F) -> &mut Self
    where
        F: Fn(UpdateContext, Next) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.wraps.push(middleware(f));
        self
    }

    /// Adds a middleware around all of the client's handlers, plugins' included, for every kind of update the client
    /// has a handler for. It gets each such update, also one no handler's filter matches, and works as
    /// [`Router::outer_middleware`] does: run [`Next`] to hand the update on, or return without it to keep the
    /// update from every handler. The first plugin installed has the outermost one.
    ///
    /// Some updates don't pass it: listeners from `ask`, `listen` and conversations get messages and button presses
    /// first, `on_raw_update` handlers always run, and
    /// [`on_unhandled_update`](Client::on_unhandled_update) handlers get the kinds the client has no other handler
    /// for. To gate a kind whatever handlers there are, add
    /// [`outer_middleware_for`](Self::outer_middleware_for) it. Once a client has a middleware, updates of these
    /// kinds are all parsed, where filters alone would have skipped those nobody wants. It runs before the client's
    /// fetch options, such as `fetch_replies`, are served.
    pub fn outer_middleware<F, Fut>(&mut self, f: F) -> &mut Self
    where
        F: Fn(UpdateContext, Next) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.middleware.push((None, middleware(f)));
        self
    }

    /// [`outer_middleware`](Self::outer_middleware) for one kind of update, which it gets even when the client has no
    /// handler for that kind. Raw and unhandled updates and the lifecycle hooks pass no middleware: with one of those
    /// kinds, installing the plugin fails with `Error::InvalidArgument`.
    pub fn outer_middleware_for<F, Fut>(&mut self, kind: UpdateKind, f: F) -> &mut Self
    where
        F: Fn(UpdateContext, Next) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.middleware.push((Some(kind), middleware(f)));
        self
    }

    /// Provides `value` to every handler and middleware of the client, which take it as a
    /// [`Dep<V>`](crate::handlers::Dep), as [`Client::provide`] does.
    pub fn provide<V: Send + Sync + 'static>(&mut self, value: V) -> &mut Self {
        self.data.insert(value);
        self
    }

    /// Provides a value that `f` makes from the update each time a handler takes it as a
    /// [`Dep<V>`](crate::handlers::Dep), and never otherwise. A value of that type provided as it is wins. In a
    /// middleware, [`data`](UpdateContext::data) doesn't have it: take it there with
    /// [`from_context`](crate::handlers::FromContext::from_context).
    pub fn provide_with<V: Send + Sync + 'static>(
        &mut self,
        f: impl Fn(&UpdateContext) -> V + Send + Sync + 'static,
    ) -> &mut Self {
        self.data.insert(Make::<V>(Box::new(f)));
        self
    }

    /// Runs `f` for the updates that pass `filter` and that no handler took, beside the bot's own
    /// [`on_unhandled_update`](Client::on_unhandled_update) handlers, which get the update even when `f` fails: its
    /// `Err` goes to `on_error`.
    pub fn on_unhandled<F, Fut, R>(&mut self, filter: Filter<Update>, f: F) -> &mut Self
    where
        F: Fn(Update) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R>> + Send + 'static,
    {
        let f = callback(f);
        let reported = move |update: Update| {
            let (f, client) = (f.clone(), update.client().clone());
            let about = HandlerError::about(UpdateKind::Unhandled, &update, Error::Timeout);
            async move {
                // Called inside the future, so a panic before its first await is caught too.
                run_reported_about(client, about, async move { f(update).await }).await;
                Ok(())
            }
        };
        self.unhandled.push((filter, callback(reported)));
        self
    }

    /// Shows `f` every error a handler, hook or plugin's own work returned, once, beside the bot's own
    /// [`on_error`](Client::on_error), which it doesn't replace. A router with an `on_error` of its own keeps its
    /// errors to itself. It runs before `on_error`, on the handler's task, so it must return quickly. Panics go to
    /// [`on_event`](Self::on_event).
    pub fn on_error(&mut self, f: impl Fn(&HandlerError) + Send + Sync + 'static) -> &mut Self {
        self.errors.push(Arc::new(f));
        self
    }

    /// Shows `f` every [`ClientEvent`], beside the bot's own [`on_event`](Client::on_event), which it doesn't replace:
    /// reconnects, handlers that panicked, and handlers that failed without an `on_error`. It runs where the event
    /// happened, some of them on the connection's task, so it must return quickly.
    pub fn on_event(&mut self, f: impl Fn(&ClientEvent) + Send + Sync + 'static) -> &mut Self {
        self.events.push(Arc::new(f));
        self
    }

    /// Runs `f` for every update as Telegram sent it, before any handler, as
    /// [`Client::on_raw_update`] does.
    pub fn on_raw_update<F, Fut>(&mut self, f: F) -> &mut Self
    where
        F: Fn(Client, RawUpdate) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.raw.push(Arc::new(move |client, update| Box::pin(f(client, update))));
        self
    }

    /// Runs `f` when `run` starts, before the first update and before the bot's own
    /// [`on_start`](Client::on_start), which it doesn't replace. `run` waits for it. An `Err` goes to `on_error` and
    /// `run` carries on.
    pub fn on_start<F, Fut>(&mut self, f: F) -> &mut Self
    where
        F: Fn(Client) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.hooks.push((UpdateKind::Start, callback(f)));
        self
    }

    /// Runs `f` as `run` returns, after the bot's own [`on_stop`](Client::on_stop), which it doesn't replace. The last
    /// plugin installed stops first. After `stop`, the running handlers have finished by then; when the connection was
    /// lost for good, some may still run. `run` waits for `f` with no limit, not even that of
    /// [`stop_with_timeout`](Client::stop_with_timeout), so bound what may hang. An `Err` goes to `on_error`.
    pub fn on_stop<F, Fut>(&mut self, f: F) -> &mut Self
    where
        F: Fn(Client) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.hooks.push((UpdateKind::Stop, callback(f)));
        self
    }

    /// Runs `f` on a task of its own while the client runs: from when `run` starts until it returns, which cancels
    /// it. A `run` whose future is dropped instead leaves the task going until the runtime ends or `run` is called
    /// again. The task holds a clone of the client. A panic ends the work until the next `run` and goes to
    /// [`on_event`](Self::on_event).
    pub fn background<F, Fut>(&mut self, f: F) -> &mut Self
    where
        F: Fn(Client) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let running: Arc<Mutex<Option<AbortHandle>>> = Arc::default();
        let swap = |slot: &Mutex<Option<AbortHandle>>, task: Option<AbortHandle>| {
            let old = std::mem::replace(&mut *slot.lock().unwrap_or_else(PoisonError::into_inner), task);
            if let Some(old) = old {
                old.abort();
            }
        };
        let slot = running.clone();
        self.on_start(move |client| {
            let work = f(client.clone());
            let work = async move {
                work.await;
                Ok(())
            };
            swap(&slot, Some(tokio::spawn(run_reported(client, UpdateKind::Start, work)).abort_handle()));
            std::future::ready(Ok(()))
        });
        self.on_stop(move |_| {
            swap(&running, None);
            std::future::ready(Ok(()))
        })
    }

    /// Lets `f` change the options of every message the client's `send_*`, `copy_*` and `forward_*` methods are
    /// about to send, `reply` and `answer` included. Drafts, edits, stories, ephemeral messages, scheduled messages
    /// sent early, answers to a request for a chat and raw requests don't come here. It runs where the send is
    /// awaited, so it should be quick.
    pub fn before_send(&mut self, f: impl Fn(&mut SendDraft<'_>) + Send + Sync + 'static) -> &mut Self {
        self.before_send.push(Arc::new(f));
        self
    }

    /// Shows `f` every message those methods sent, once Telegram accepted it; an album one message at a time.
    /// [`copy_messages`](Client::copy_messages) answers with ids alone, so what it sent doesn't come here. It runs
    /// before the send returns to its caller, so it should be quick: spawn a task for work that waits.
    pub fn after_send(&mut self, f: impl Fn(&Message) + Send + Sync + 'static) -> &mut Self {
        self.after_send.push(Arc::new(f));
        self
    }

    /// Adds everything collected to the client, under `name`.
    pub(crate) fn finish(self, name: String) -> Result<()> {
        use UpdateKind::{Connect, Disconnect, Raw, Start, Stop, Unhandled};
        let passes_none =
            |kind: &Option<UpdateKind>| matches!(kind, Some(Raw | Unhandled | Start | Stop | Connect | Disconnect));
        let mut kinds = self.middleware.iter().map(|(kind, _)| kind).chain(self.gates.iter().map(|(kind, _)| kind));
        if kinds.any(passes_none) {
            return Err(Error::InvalidArgument("updates of this kind pass no gate and no middleware"));
        }
        let handlers = &self.client.0.handlers;
        // Held to the end, so two plugins of one name can't both pass the check.
        let mut installed = self.client.0.plugins.write().unwrap_or_else(PoisonError::into_inner);
        installed.refuse_repeated(&name)?;
        let own_group = FIRST_GROUP + installed.names.len() as i32;
        handlers.add(|table| {
            for Included { router, group, stop } in self.routers {
                let id = next_id();
                table.mount(id, router.0);
                table.configure_registered(Registered::Router(id), Some(group.unwrap_or(own_group)), stop);
            }
            for (kind, gate) in &self.gates {
                table.surround(*kind, |around| around.gates.push((kind.is_some(), gate.clone())));
            }
            for (kind, mw) in &self.middleware {
                table.surround(*kind, |around| around.outer.push((kind.is_some(), mw.clone())));
            }
            for mw in &self.wraps {
                table.surround(None, |around| around.wraps.push(mw.clone()));
            }
            table.layer.data.extend(&self.data);
            for (filter, f) in self.unhandled {
                let id = next_id();
                table.unhandled.add(id, filter, Target::Call(f));
                // A group of its own: in a shared one, the first match would keep the update from the others.
                table.configure(UpdateKind::Unhandled, id, Some(i32::MIN.wrapping_add(id as i32)), false);
            }
            table.raw.extend(self.raw.into_iter().map(|f| (next_id(), f)));
            table.hooks.plugins.extend(self.hooks);
        });
        self.client.0.events.watch(self.events, self.errors);
        installed.before_send.extend(self.before_send);
        installed.after_send.extend(self.after_send);
        installed.names.push(name);
        Ok(())
    }
}

/// A plugin's router just added with [`Setup::include_router`]: set its group, or make it keep what it takes.
pub struct IncludedRouter<'a>(&'a mut Included);

// Both take effect at once; `self` comes back only for chaining, so dropping it is fine.
#[allow(clippy::return_self_not_must_use)]
impl IncludedRouter<'_> {
    /// Runs the router in this group of the client's in place of the plugin's own, which comes before the bot's:
    /// one above the bot's groups runs after them.
    pub fn group(self, group: i32) -> Self {
        self.0.group = Some(group);
        self
    }

    /// When one of the router's handlers takes an update, the groups after it, the bot's among them, don't get it.
    pub fn stop(self) -> Self {
        self.0.stop = true;
        self
    }
}

impl fmt::Debug for IncludedRouter<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IncludedRouter").field("group", &self.0.group).field("stop", &self.0.stop).finish()
    }
}

/// The options of a message about to be sent, for [`Setup::before_send`] to read and change.
pub struct SendDraft<'a>(&'a mut SendOptions);

impl fmt::Debug for SendDraft<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SendDraft").field("silent", &self.silent()).field("protected", &self.protected()).finish()
    }
}

impl SendDraft<'_> {
    /// Whether the message goes out without a notification sound.
    pub fn silent(&self) -> bool {
        self.0.disable_notification
    }

    /// Sends the message without a notification sound, or with one.
    pub fn set_silent(&mut self, silent: bool) {
        self.0.disable_notification = silent;
    }

    /// Whether recipients are kept from forwarding and saving the message.
    pub fn protected(&self) -> bool {
        self.0.protect_content
    }

    /// Keeps recipients from forwarding and saving the message, or lets them. An inline bot's result
    /// ([`send_inline_bot_result`](Client::send_inline_bot_result)) can't be protected: that send then fails.
    pub fn set_protected(&mut self, protected: bool) {
        self.0.protect_content = protected;
    }

    /// The keyboard the message carries.
    pub fn reply_markup(&self) -> Option<&ReplyMarkup> {
        self.0.reply_markup.as_ref()
    }

    /// Puts a keyboard on the message, in place of the one it had, or takes it off. Albums and forwards carry none.
    pub fn set_reply_markup(&mut self, markup: Option<ReplyMarkup>) {
        self.0.reply_markup = markup;
    }
}

/// What a send returns, as the messages in it.
pub(crate) trait Sent {
    fn messages(&self) -> &[Message];
}

impl Sent for Message {
    fn messages(&self) -> &[Message] {
        std::slice::from_ref(self)
    }
}

impl Sent for Vec<Message> {
    fn messages(&self) -> &[Message] {
        self
    }
}

/// The ids `copy_messages` answers with: there is no message to show.
impl Sent for Vec<i32> {
    fn messages(&self) -> &[Message] {
        &[]
    }
}

impl Client {
    /// Whether a press with `data` is the `Captcha` plugin's to judge, so the plugins that hold people up leave it
    /// alone. Without that plugin it is made-up data like any other, and gets past nobody.
    pub(crate) fn is_captcha_press(&self, data: &str) -> bool {
        data.starts_with(captcha::PREFIX)
            && self.0.plugins.read().unwrap_or_else(PoisonError::into_inner).refuse_repeated("captcha").is_err()
    }

    pub(crate) fn before_send(&self, options: &mut SendOptions) {
        // Cloned out, so a hook that installs a plugin or sends something finds the lock free.
        let hooks = self.0.plugins.read().unwrap_or_else(PoisonError::into_inner).before_send.clone();
        for hook in hooks {
            hook(&mut SendDraft(options));
        }
    }

    /// Whether an `after_send` hook is there.
    pub(crate) fn watches_sends(&self) -> bool {
        !self.0.plugins.read().unwrap_or_else(PoisonError::into_inner).after_send.is_empty()
    }

    pub(crate) fn after_send(&self, sent: &impl Sent) {
        let hooks = self.0.plugins.read().unwrap_or_else(PoisonError::into_inner).after_send.clone();
        for hook in hooks {
            sent.messages().iter().for_each(|message| hook(message));
        }
    }
}
