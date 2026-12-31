use std::marker::PhantomData;
use std::ops::{ControlFlow, Deref, DerefMut};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

use super::Entities;
use super::listeners::{Listeners, Offer};
use super::nested::{self, Chosen, Flow, Layer, Plan};
pub(crate) use super::tasks::run_hook;
#[cfg(feature = "plugins")]
pub(crate) use super::tasks::run_reported;
#[cfg(feature = "plugins")]
pub(crate) use super::tasks::run_reported_about;
use super::tasks::{Job, Tasks, guard, report};
use crate::Client;
use crate::client::Me;
use crate::filters::{Facts, Filter, Inspect, PeerKinds, Pred};
use crate::handlers::{
    BoxFuture, Callback, Data, Endpoint, ErrorCallback, Event, GateFn, Glance, HandlerId, HandlerInfo, Item, Mw,
    RawCallback, Registered, Routed, Verdict, callback, erased,
};
use crate::raw::base;
use crate::session::Events;
use crate::types::messages_and_media::transcription::Transcriptions;
use crate::types::{
    BoostUpdate, BotSubscriptionUpdated, BusinessConnection, CallbackQuery, ChatActionUpdated, ChatBoostRemoved,
    ChatBoostUpdated, ChatJoinRequest, ChatMemberUpdated, ChosenInlineResult, DeletedBusinessMessages,
    DeletedEphemeralMessages, DeletedMessages, DraftUpdated, EphemeralMessage, GuestMessage, InlineQuery,
    ManagedBotUpdated, Message, MessageGenerationStopped, MessageReactionCountUpdated, MessageReactionUpdated,
    NewLogin, OtherUpdate, PendingJoinRequestsUpdated, PinnedMessagesUpdated, PollAnswer, PollUpdated,
    PreCheckoutQuery, PurchasedPaidMedia, RawUpdate, ReactionsUpdated, ReadHistoryUpdated, ServiceNotification,
    SharedWidgetQuery, ShippingQuery, StarsBalanceUpdated, Story, TonWalletState, TranscriptionUpdated,
    UserStatusUpdated, WidgetDataUpdated, WidgetQuery,
};

/// What is known of an update's routes before it is parsed: the ones that matched, and the first undecided one.
#[derive(Default)]
struct Scan {
    matched: Vec<usize>,
    resume: Option<usize>,
    /// `None` when the plugins' gates weren't asked yet.
    gated: Option<Gated>,
}

/// For an update that is parsed already: nothing is decided.
const PARSED: Scan = Scan { matched: Vec::new(), resume: Some(0), gated: None };

/// What the plugins' gates left on an update they let on.
#[derive(Default)]
struct Gated {
    checks: Vec<Mw>,
    data: Data,
}

static NEXT_ID: AtomicU32 = AtomicU32::new(0);

/// A new route or router id. Ids are shared by every client and router in the process, so a route registered on a
/// [`Router`](crate::handlers::Router) before it is included keeps its id, and are never reused.
pub(crate) fn next_id() -> u32 {
    // A compare-exchange loop rather than `fetch_update`, which newer Rust deprecates and 1.85 has no successor for.
    let mut id = NEXT_ID.load(Ordering::Relaxed);
    loop {
        let next = id.checked_add(1).expect("more than 4 billion handlers were registered");
        match NEXT_ID.compare_exchange_weak(id, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(current) => id = current,
        }
    }
}

#[derive(Clone)]
pub(crate) struct Route {
    pub(crate) group: i32,
    pub(crate) stop: bool,
    pub(crate) id: u32,
    pub(crate) filter: Pred,
    pub(crate) step: Step,
}

/// What a route is registered to run once its filter matches.
pub(crate) enum Target<T> {
    /// A handler from a `Client::on_*` or `Router::on_*` method.
    Call(Callback<T>),
    /// A handler that takes values from the update's context, from `Observer::handle`. It only runs in the update's
    /// task, after the update is parsed.
    Handle(Endpoint),
}

/// A [`Target`] as the walk runs it, or an included router.
#[derive(Clone)]
pub(crate) enum Step {
    Call(Callback<Item>),
    Handle(Endpoint),
    /// An included router: its own routes for this kind decide. Its filter is unused.
    Router(Mount),
}

/// An included router, as one route in its parent's list for a kind.
#[derive(Clone)]
pub(crate) struct Mount {
    pub(crate) node: Arc<Router>,
    /// The router's list for this route's kind.
    list: fn(&Router) -> &List,
    /// Whether an outer middleware runs for this kind in the router or in one included in it, so its routes can't be
    /// tested before the update is parsed.
    pub(crate) deferred: bool,
}

impl Mount {
    pub(crate) fn list(&self) -> &List {
        (self.list)(&self.node)
    }

    /// `Some(false)` when the raw update's facts show nothing in the router can match it, so it is never parsed for
    /// the router; `None` when only the parsed update can tell.
    fn decide(&self, facts: &Facts<'_>) -> Option<bool> {
        let list = self.list();
        if list.filter.as_ref().is_some_and(|filter| filter.decide(facts) == Some(false)) {
            return Some(false);
        }
        if self.deferred || list.scan(facts).is_some() { None } else { Some(false) }
    }
}

impl Route {
    /// The route's verdict on the raw update's facts, for the walk before parsing.
    pub(super) fn decide(&self, facts: &Facts<'_>) -> Option<bool> {
        match &self.step {
            Step::Call(_) => self.filter.decide(facts),
            // A match needs the parsed update, since the handler only runs in the update's task.
            Step::Handle(_) => self.filter.decide(facts).filter(|&matched| !matched),
            Step::Router(mount) => mount.decide(facts),
        }
    }
}

/// The routes for the kinds of update that are a `T`. Only what goes in is typed: the [`List`] behind it, with the
/// walk over it, is compiled once for every kind.
pub(crate) struct Handlers<T> {
    list: List,
    of: PhantomData<fn(T)>,
}

impl<T> Default for Handlers<T> {
    fn default() -> Self {
        Handlers { list: List::default(), of: PhantomData }
    }
}

impl<T> Clone for Handlers<T> {
    fn clone(&self) -> Self {
        Handlers { list: self.list.clone(), of: PhantomData }
    }
}

impl<T> Deref for Handlers<T> {
    type Target = List;

    fn deref(&self) -> &List {
        &self.list
    }
}

impl<T> DerefMut for Handlers<T> {
    fn deref_mut(&mut self) -> &mut List {
        &mut self.list
    }
}

impl<T: 'static> Handlers<T> {
    pub(crate) fn push(&mut self, id: u32, filter: Filter<T>, callback: Callback<T>) {
        self.add(id, filter, Target::Call(callback));
    }

    pub(crate) fn add(&mut self, id: u32, filter: Filter<T>, target: Target<T>) {
        let step = match target {
            Target::Call(callback) => Step::Call(erased(callback)),
            Target::Handle(endpoint) => Step::Handle(endpoint),
        };
        self.list.add(id, filter.into_pred(), step);
    }

    /// Adds a filter every update must pass before the router's routes see it.
    pub(crate) fn restrict(&mut self, filter: Filter<T>) {
        let filter = filter.into_pred();
        self.list.filter = Some(match self.list.filter.take() {
            Some(old) => old.and(filter),
            None => filter,
        });
    }
}

impl<T: Routed> Handlers<T> {
    /// `true` if a handler's filter matched, so a handler runs, or the update reached an included router or a
    /// handler that takes values, which decide in the update's task. In that last case, with nothing matched before,
    /// the task takes the unhandled-update fallback `dispatch` left in `tasks`, for when nothing there takes it either.
    fn finish(&self, kind: UpdateKind, tasks: &mut Tasks, me: &Me, scan: Scan, item: T) -> bool {
        match self.list.choose(kind, tasks, me, scan, &item) {
            ControlFlow::Break(handled) => handled,
            // Boxed only now, so an update no handler wants never is.
            ControlFlow::Continue(job) => {
                tasks.start(kind, Box::new(item), job);
                true
            }
        }
    }
}

/// The routes for one kind of update, whatever its type.
#[derive(Clone, Default)]
pub(crate) struct List {
    pub(crate) routes: Arc<Vec<Route>>,
    /// A router's own filter for this kind, which an update must pass before the router's routes see it. Only
    /// included routers have one.
    pub(crate) filter: Option<Pred>,
    /// What plugins put around the list. Only the client's own lists have any.
    pub(crate) plugins: Option<Arc<Around>>,
}

/// The plugins' part in one kind of update, in the order they were installed. A `true` beside one means that it was
/// added for this kind alone, which makes the client take part in the kind even without a route for it.
#[derive(Clone, Default)]
pub(crate) struct Around {
    /// Asked by the dispatcher itself, before an update is parsed or given a task.
    pub(crate) gates: Vec<(bool, GateFn)>,
    /// Around the whole list, the first one outermost: each update of the kind runs through it.
    pub(crate) outer: Vec<(bool, Mw)>,
    /// Around the handlers of an update that has any, inside `outer`.
    pub(crate) wraps: Vec<Mw>,
}

impl List {
    pub(crate) fn is_empty(&self) -> bool {
        self.routes.is_empty()
            && !self.gates().iter().any(|(scoped, _)| *scoped)
            && !self.outer().iter().any(|(scoped, _)| *scoped)
    }

    fn gates(&self) -> &[(bool, GateFn)] {
        self.plugins.as_ref().map_or(&[], |plugins| &plugins.gates)
    }

    pub(super) fn outer(&self) -> &[(bool, Mw)] {
        self.plugins.as_ref().map_or(&[], |plugins| &plugins.outer)
    }

    pub(super) fn wraps(&self) -> &[Mw] {
        self.plugins.as_ref().map_or(&[], |plugins| &plugins.wraps)
    }

    fn remove(&mut self, id: u32) -> bool {
        if !self.routes.iter().any(|r| r.id == id) {
            return false;
        }
        Arc::make_mut(&mut self.routes).retain(|r| r.id != id);
        true
    }

    /// Removes the route or included router `id` from this list, or, through `inner`, from the router included here
    /// that holds it.
    fn remove_deep(&mut self, id: u32, inner: &dyn Fn(&mut Router) -> bool) -> bool {
        if self.remove(id) {
            return true;
        }
        let holder = |r: &Route| matches!(&r.step, Step::Router(mount) if mount.list().contains(id));
        let Some(at) = self.routes.iter().position(holder) else { return false };
        match &mut Arc::make_mut(&mut self.routes)[at].step {
            Step::Router(mount) => inner(Arc::make_mut(&mut mount.node)),
            Step::Call(_) | Step::Handle(_) => false,
        }
    }

    fn contains(&self, id: u32) -> bool {
        self.routes.iter().any(|r| r.id == id || matches!(&r.step, Step::Router(mount) if mount.list().contains(id)))
    }

    /// Whether an included router here can't be tested before the update is parsed.
    fn deferred(&self) -> bool {
        self.routes.iter().any(|r| matches!(&r.step, Step::Router(mount) if mount.deferred))
    }

    /// Lists the routes in run order; an included router's routes take its place.
    fn describe(&self, kind: UpdateKind, list: &mut Vec<HandlerInfo>) {
        for route in self.routes.iter() {
            match &route.step {
                Step::Router(mount) => mount.list().describe(kind, list),
                Step::Call(_) | Step::Handle(_) => {
                    list.push(HandlerInfo::new(kind, route.id, Some(route.group), route.stop));
                }
            }
        }
    }

    fn add(&mut self, id: u32, filter: Pred, step: Step) {
        self.insert(Route { group: 0, stop: false, id, filter, step });
    }

    fn insert(&mut self, route: Route) {
        let routes = Arc::make_mut(&mut self.routes);
        let at = routes.partition_point(|r| (r.group, r.id) < (route.group, route.id));
        routes.insert(at, route);
    }

    fn configure(&mut self, id: u32, group: Option<i32>, stop: bool) {
        if let Some(at) = self.routes.iter().position(|r| r.id == id) {
            let mut route = Arc::make_mut(&mut self.routes).remove(at);
            route.group = group.unwrap_or(route.group);
            route.stop |= stop;
            self.insert(route);
        }
    }

    /// Adds to `matched` the routes from `start` on that `test` takes, up to the first one it can't decide, whose
    /// index comes back.
    fn walk(&self, start: usize, matched: &mut Vec<usize>, test: impl Fn(&Route) -> Option<bool>) -> Option<usize> {
        let mut group = matched.last().map(|&i| self.routes[i].group);
        for (i, route) in self.routes.iter().enumerate().skip(start) {
            if group == Some(route.group) {
                continue;
            }
            match test(route) {
                None => return Some(i),
                Some(false) => continue,
                Some(true) => matched.push(i),
            }
            if route.stop {
                break;
            }
            group = Some(route.group);
        }
        None
    }

    /// Walks the filters that the raw update's facts decide; returns the route the first other one is on.
    pub(super) fn match_facts(&self, facts: &Facts<'_>, matched: &mut Vec<usize>) -> Option<usize> {
        self.walk(0, matched, |route| route.decide(facts))
    }

    /// Goes on from `start` with `test` on the parsed update, up to a route the update's task decides: middleware may
    /// wait, so a router and a handler that takes values are left to it, with the rest of the walk.
    pub(super) fn match_item(
        &self,
        start: usize,
        matched: &mut Vec<usize>,
        test: impl Fn(&Pred) -> bool,
    ) -> Option<usize> {
        self.walk(start, matched, |route| match &route.step {
            Step::Call(_) => Some(test(&route.filter)),
            Step::Handle(_) | Step::Router(_) => None,
        })
    }

    /// Walks the raw update's facts. `None` when nothing can match, so the update is never parsed; a miss
    /// allocates nothing.
    fn scan(&self, facts: &Facts<'_>) -> Option<Scan> {
        // The plugins' middleware sees every update of the kind, whatever the filters inside say.
        if !self.outer().is_empty() {
            return (!self.is_empty()).then_some(PARSED);
        }
        let mut matched = Vec::new();
        let resume = self.match_facts(facts, &mut matched);
        (!matched.is_empty() || resume.is_some()).then_some(Scan { matched, resume, gated: None })
    }

    /// Asks the plugins' gates about an update. `None` when one kept it, or panicked.
    fn ask(&self, events: &Events, mut glance: Glance<'_>) -> Option<Gated> {
        let mut checks = Vec::new();
        for (_, gate) in self.gates() {
            match guard(events, glance.kind(), glance.chat_id(), || gate(&mut glance))?.0 {
                Verdict::Pass => {}
                Verdict::Keep => return None,
                Verdict::Check(mw) => checks.push(mw),
                Verdict::Answer(mw) => {
                    checks.push(mw);
                    break;
                }
            }
        }
        Some(Gated { checks, data: glance.into_data() })
    }

    /// [`ask`](Self::ask), then [`scan`](Self::scan), for an update that isn't parsed yet: `Break` with whether it
    /// was handled when it goes no further.
    fn gated_scan(&self, events: &Events, facts: &Facts<'_>, glance: Glance<'_>) -> ControlFlow<bool, Scan> {
        if self.gates().is_empty() {
            return self.scan(facts).map_or(ControlFlow::Break(false), ControlFlow::Continue);
        }
        let Some(gated) = self.ask(events, glance) else { return ControlFlow::Break(true) };
        let scan = if gated.checks.is_empty() { self.scan(facts) } else { Some(PARSED) };
        match scan {
            Some(scan) => ControlFlow::Continue(Scan { gated: Some(gated), ..scan }),
            None => ControlFlow::Break(false),
        }
    }

    /// What the update's task has to run, or `Break` with whether the update was handled when it gets none; see
    /// [`Handlers::finish`].
    fn choose(
        &self,
        kind: UpdateKind,
        tasks: &mut Tasks,
        me: &Me,
        scan: Scan,
        item: &dyn Event,
    ) -> ControlFlow<bool, Job> {
        if self.is_empty() {
            return ControlFlow::Break(false);
        }
        let Scan { mut matched, mut resume, gated } = scan;
        let gated = match gated {
            Some(gated) => gated,
            None if self.gates().is_empty() => Gated::default(),
            None => {
                let facts = item.view(me);
                let glance = Glance::parsed(kind, &facts, item);
                let Some(gated) = self.ask(&tasks.events, glance) else { return ControlFlow::Break(true) };
                gated
            }
        };
        // With middleware around the list, the whole walk is the update's task's.
        if !gated.checks.is_empty() || !self.outer().is_empty() {
            let fallback = tasks.fallback.take();
            let rest = self.rest(kind, Plan::Whole(gated.checks), gated.data, fallback);
            return ControlFlow::Continue(Job { fetch: false, ..Job::rest(rest) });
        }
        if let Some(start) = resume {
            let (facts, chat_id) = (item.view(me), item.about().chat_id);
            let events = &tasks.events;
            resume = self.match_item(start, &mut matched, |filter| {
                guard(events, kind, chat_id, || filter.eval(&facts, item.as_any())).unwrap_or(false)
            });
        }
        if matched.is_empty() && resume.is_none() {
            return ControlFlow::Break(false);
        }
        let fallback = if matched.is_empty() { tasks.fallback.take() } else { None };
        let group = matched.last().map(|&i| self.routes[i].group);
        let rest = resume.map(|at| (at, group));
        if !self.wraps().is_empty() {
            let plan = Plan::Chosen(Chosen { matched, rest });
            return ControlFlow::Continue(Job::rest(self.rest(kind, plan, gated.data, fallback)));
        }
        // Only plain handlers match before the task starts: the walk stops at any other route.
        let mut callbacks = matched.iter().filter_map(|&i| match &self.routes[i].step {
            Step::Call(callback) => Some(callback.clone()),
            Step::Handle(_) | Step::Router(_) => None,
        });
        let (first, more) = (callbacks.next(), callbacks.collect());
        let rest = rest.map(|rest| {
            let plan = Plan::Chosen(Chosen { matched: Vec::new(), rest: Some(rest) });
            self.rest(kind, plan, gated.data, fallback)
        });
        ControlFlow::Continue(Job { fetch: true, first, more, rest })
    }

    fn rest(&self, kind: UpdateKind, plan: Plan, data: Data, fallback: Option<Fallback>) -> Box<Rest> {
        Box::new(Rest { list: self.clone(), kind, plan, data, fallback })
    }
}

/// The part of an update's walk that its task carries out.
pub(crate) struct Rest {
    list: List,
    kind: UpdateKind,
    plan: Plan,
    data: Data,
    /// Gets the update when the walk ends with nothing having taken it.
    fallback: Option<Fallback>,
}

impl Rest {
    // Boxed, so that a task without one doesn't hold room for it.
    pub(super) fn run(self, item: Item) -> BoxFuture {
        Box::pin(async move {
            let Rest { list, kind, plan, data, fallback } = self;
            let client = item.origin().clone();
            let flow = nested::resume(list, kind, plan, data, item).await?;
            if let (Flow::Unhandled, Some(fallback)) = (flow, fallback) {
                fallback.run(client).await;
            }
            Ok(())
        })
    }
}

/// What `on_unhandled_update` handlers get when the update's walk ends in its task with nothing having taken it.
pub(crate) struct Fallback {
    unhandled: List,
    update: base::Update,
    entities: Arc<Entities>,
}

impl Fallback {
    /// Runs the unhandled-update handlers. Their `Err` goes to `on_error` as theirs, not as the walk's kind.
    async fn run(self, client: Client) {
        let item = Update::parse(&client, self.update, &self.entities);
        let about = item.about();
        let kind = UpdateKind::Unhandled;
        let plan = Plan::Chosen(Chosen { matched: Vec::new(), rest: Some((0, None)) });
        if let Err(error) = nested::resume(self.unhandled, kind, plan, Data::default(), Box::new(item)).await {
            let on_error = client.0.handlers.current().on_error.clone();
            report(on_error, client.0.events.clone(), about.failed(kind, error)).await;
        }
    }
}

impl Handlers<Message> {
    fn run(
        &self,
        kind: UpdateKind,
        tasks: &mut Tasks,
        client: &Client,
        raw: base::Message,
        entities: &Entities,
    ) -> bool {
        self.run_business(kind, tasks, client, raw, entities, None)
    }

    /// `true` if a listener or a handler took the message.
    fn run_business(
        &self,
        kind: UpdateKind,
        tasks: &mut Tasks,
        client: &Client,
        mut raw: base::Message,
        entities: &Entities,
        business: Option<(String, Option<base::Message>)>,
    ) -> bool {
        // Only new messages reach listeners: never edits, and never business messages.
        let listening =
            kind == UpdateKind::Message && business.is_none() && client.0.handlers.listeners.messages.waiting();
        if self.is_empty() && !listening {
            return false;
        }
        let me = client.0.me.lock().unwrap().clone();
        if let base::Message::Message(m) = &mut raw {
            Message::fill_rich_text(m);
        }
        let facts = Facts::message(&raw, PeerKinds::message(&raw, entities), &me).via_business(business.is_some());
        let scan = if listening {
            // What a listener takes passes no gate: `finish` asks them about the rest.
            self.scan(&facts)
        } else {
            match self.gated_scan(&tasks.events, &facts, Glance::message(client, kind, &facts, &raw, entities)) {
                ControlFlow::Break(handled) => return handled,
                ControlFlow::Continue(scan) => Some(scan),
            }
        };
        let Some(mut message) = Message::from_raw(client, raw, entities) else { return false };
        if let Some((connection_id, reply_to)) = business {
            message.set_business(client, connection_id, reply_to, entities);
        }
        if listening {
            match listened(kind, tasks, client.0.handlers.listeners.messages.offer(message, &me)) {
                Some(m) => message = m,
                None => return true,
            }
        }
        // Gates see the update even when no handler wants it.
        let scan = scan.or_else(|| (!self.gates().is_empty()).then(Scan::default));
        scan.is_some_and(|scan| self.finish(kind, tasks, &me, scan, message))
    }

    /// A new message a listener gave back: the other listeners, then the handlers, get it. One a full hold pushed
    /// out (`evicted`) skips every hold.
    fn redeliver(&self, tasks: &mut Tasks, client: &Client, message: Message, evicted: bool) {
        let me = client.0.me.lock().unwrap().clone();
        let messages = &client.0.handlers.listeners.messages;
        let offer = if evicted { messages.offer_evicted(message, &me) } else { messages.offer(message, &me) };
        let Some(message) = listened(UpdateKind::Message, tasks, offer) else { return };
        if !self.is_empty() {
            self.finish(UpdateKind::Message, tasks, &me, PARSED, message);
        }
    }
}

/// What a new message offered to the listeners leaves for the handlers; `None` once one of the listeners, or a
/// next-step handler, took it.
fn listened(kind: UpdateKind, tasks: &mut Tasks, offer: Offer<Message>) -> Option<Message> {
    match offer {
        Offer::Claimed => None,
        Offer::Call(callback, m) => {
            tasks.run(kind, m, callback);
            None
        }
        Offer::Unclaimed(m) | Offer::Stranger(m, _) => Some(m),
    }
}

type Hook = Option<(u32, Callback<Client>)>;

/// The lifecycle hooks, one of each kind: registering again replaces. Plugins have their own, which all run.
#[derive(Default, Clone)]
pub(crate) struct Hooks {
    start: Hook,
    stop: Hook,
    connect: Hook,
    disconnect: Hook,
    /// The plugins' start and stop hooks, in the order they were installed.
    pub(crate) plugins: Vec<(UpdateKind, Callback<Client>)>,
}

impl Hooks {
    fn slot(&mut self, kind: UpdateKind) -> Option<&mut Hook> {
        match kind {
            UpdateKind::Start => Some(&mut self.start),
            UpdateKind::Stop => Some(&mut self.stop),
            UpdateKind::Connect => Some(&mut self.connect),
            UpdateKind::Disconnect => Some(&mut self.disconnect),
            _ => None,
        }
    }

    pub(crate) fn set(&mut self, kind: UpdateKind, id: u32, hook: Callback<Client>) {
        if let Some(slot) = self.slot(kind) {
            *slot = Some((id, hook));
        }
    }

    fn remove(&mut self, kind: UpdateKind, id: u32) -> bool {
        self.slot(kind).and_then(|slot| slot.take_if(|(i, _)| *i == id)).is_some()
    }

    /// The hooks of `kind` in the order they run. Plugins start before the bot's own hook and stop after it, the last
    /// one installed first, so the bot's hooks run while every plugin works.
    pub(crate) fn get(&self, kind: UpdateKind) -> Vec<Callback<Client>> {
        let own = match kind {
            UpdateKind::Start => &self.start,
            UpdateKind::Stop => &self.stop,
            UpdateKind::Connect => &self.connect,
            UpdateKind::Disconnect => &self.disconnect,
            _ => return Vec::new(),
        };
        let own = own.iter().map(|(_, hook)| hook);
        let plugins = self.plugins.iter().filter(|(k, _)| *k == kind).map(|(_, hook)| hook);
        if kind == UpdateKind::Stop {
            own.chain(plugins.rev()).cloned().collect()
        } else {
            plugins.chain(own).cloned().collect()
        }
    }

    fn describe(&self, list: &mut Vec<HandlerInfo>) {
        let hooks = [
            (UpdateKind::Start, &self.start),
            (UpdateKind::Stop, &self.stop),
            (UpdateKind::Connect, &self.connect),
            (UpdateKind::Disconnect, &self.disconnect),
        ];
        for (kind, hook) in hooks {
            list.extend(hook.as_ref().map(|(id, _)| HandlerInfo::new(kind, *id, None, false)));
        }
    }
}

/// Each kind line gives its `UpdateKind`, `Router` list, `configure` arm and `Update` variant, and the names of its
/// [`Router`](crate::handlers::Router) methods; its routes get the standard arm.
/// A parse may return `T` or `Option<T>` (`.into()` turns both into `Option<T>`); `None` skips the update.
/// Kinds without routes are dispatched by hand in `dispatch`, and parsed by hand in `Update::by_hand`.
macro_rules! update_kinds {
    (
        |$client:ident, $entities:ident, $me:ident|
        $($(#[$doc:meta])* $field:ident / $on:ident: $kind:ident => $ty:ty {
            $($variant:ident($u:ident) => $parse:expr),* $(,)?
        })*
    ) => {
        /// Which handler route an update or a handler belongs to; [`HandlerError::kind`] says which one failed.
        /// Each variant names the `Client::on_*` method that registers it.
        ///
        /// [`HandlerError::kind`]: crate::handlers::HandlerError::kind
        #[non_exhaustive]
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        #[cfg_attr(feature = "serde", derive(serde::Serialize))]
        pub enum UpdateKind {
            $($(#[$doc])* $kind,)*
            /// Every update unparsed, before filtering: [`on_raw_update`](crate::Client::on_raw_update).
            Raw,
            /// Updates no other handler took: [`on_unhandled_update`](crate::Client::on_unhandled_update).
            Unhandled,
            /// The hook `run` awaits before the first update: [`on_start`](crate::Client::on_start).
            Start,
            /// The hook that runs as `run` returns: [`on_stop`](crate::Client::on_stop).
            Stop,
            /// The hook for the main connection coming back: [`on_connect`](crate::Client::on_connect).
            Connect,
            /// The hook for the main connection being lost or closed: [`on_disconnect`](crate::Client::on_disconnect).
            Disconnect,
        }

        /// An update no other handler took, as [`on_unhandled_update`](crate::Client::on_unhandled_update) gets it:
        /// one variant per typed event, named after its [`UpdateKind`], and [`Other`](Update::Other) for the updates
        /// vaegram has no typed event for yet.
        ///
        /// As typed events are added, the updates they cover leave `Other` for a new variant, in any release. Match
        /// the variants you need and keep a `_` arm; don't rely on an update staying in `Other`.
        #[non_exhaustive]
        #[derive(Clone, Debug)]
        #[cfg_attr(feature = "serde", derive(serde::Serialize))]
        pub enum Update {
            $($(#[$doc])* $kind(Box<$ty>),)*
            /// An update with no typed event yet.
            Other(OtherUpdate),
        }

        impl Update {
            /// The [`Client`] that received this update.
            pub fn client(&self) -> &Client {
                match self {
                    $(Update::$kind(item) => Inspect::client(&**item),)*
                    Update::Other(other) => other.client(),
                }
            }

            /// The route the update's typed event has. `None` for [`Other`](Update::Other).
            pub fn kind(&self) -> Option<UpdateKind> {
                match self {
                    $(Update::$kind(_) => Some(UpdateKind::$kind),)*
                    Update::Other(_) => None,
                }
            }

            /// What filters see: the typed event's facts, and no chat or sender for `Other`.
            pub(crate) fn subject_facts<'a>(&'a self, me: &'a Me) -> Facts<'a> {
                match self {
                    $(Update::$kind(item) => Inspect::facts(&**item, me),)*
                    Update::Other(_) => Facts::query(0, 0, &[], PeerKinds::of(None, false), me),
                }
            }

            /// The update as its typed event, or as `Other` when it has none or doesn't parse.
            fn parse($client: &Client, update: base::Update, shared: &Arc<Entities>) -> Update {
                let $entities: &Entities = shared;
                let typed: Option<Update> = match update.clone() {
                    $($(base::Update::$variant($u) => {
                        let item: Option<$ty> = $parse.into();
                        item.map(|item| Update::$kind(Box::new(item)))
                    })*)*
                    update => Update::by_hand($client, update, $entities),
                };
                typed.unwrap_or_else(|| {
                    Update::Other(OtherUpdate::new($client, RawUpdate { update, entities: shared.clone() }))
                })
            }
        }

        impl Routed for Update {
            fn chat_id(&self) -> Option<i64> {
                match self {
                    $(Update::$kind(item) => Routed::chat_id(&**item),)*
                    Update::Other(_) => None,
                }
            }

            fn message_id(&self) -> Option<i32> {
                match self {
                    $(Update::$kind(item) => Routed::message_id(&**item),)*
                    Update::Other(_) => None,
                }
            }

            fn user_id(&self) -> Option<i64> {
                match self {
                    $(Update::$kind(item) => Routed::user_id(&**item),)*
                    Update::Other(_) => None,
                }
            }

            fn query_id(&self) -> Option<i64> {
                match self {
                    $(Update::$kind(item) => Routed::query_id(&**item),)*
                    Update::Other(_) => None,
                }
            }

            fn order_key(&self) -> Option<i64> {
                match self {
                    $(Update::$kind(item) => Routed::order_key(&**item),)*
                    Update::Other(_) => None,
                }
            }
        }

        #[derive(Default, Clone)]
        pub(crate) struct Router {
            $(pub(crate) $field: Handlers<$ty>,)*
            pub(crate) unhandled: Handlers<Update>,
            pub(crate) raw: Vec<(u32, RawCallback)>,
            /// The client's `on_error`, or an included router's own.
            pub(crate) on_error: Option<ErrorCallback>,
            pub(crate) hooks: Hooks,
            /// The client's provided values, or an included router's middleware and values.
            pub(crate) layer: Layer,
        }

        impl Router {
            pub(crate) fn configure(&mut self, kind: UpdateKind, id: u32, group: Option<i32>, stop: bool) {
                match kind {
                    $(UpdateKind::$kind => self.$field.configure(id, group, stop),)*
                    UpdateKind::Unhandled => self.unhandled.configure(id, group, stop),
                    UpdateKind::Raw
                    | UpdateKind::Start
                    | UpdateKind::Stop
                    | UpdateKind::Connect
                    | UpdateKind::Disconnect => {}
                }
            }

            /// Removes a route here or in an included router.
            pub(crate) fn remove(&mut self, kind: UpdateKind, id: u32) -> bool {
                match kind {
                    $(UpdateKind::$kind => self.$field.remove_deep(id, &|r| r.remove(kind, id)),)*
                    UpdateKind::Unhandled => self.unhandled.remove(id),
                    UpdateKind::Raw => {
                        let before = self.raw.len();
                        self.raw.retain(|(i, _)| *i != id);
                        self.raw.len() != before
                    }
                    UpdateKind::Start | UpdateKind::Stop | UpdateKind::Connect | UpdateKind::Disconnect => {
                        self.hooks.remove(kind, id)
                    }
                }
            }

            /// Includes `child` as the route `id` of every kind it has a route, or an outer middleware of its own,
            /// for. Its routes keep their ids.
            pub(crate) fn mount(&mut self, id: u32, child: Router) {
                let child = Arc::new(child);
                $(
                    if !child.$field.is_empty() || child.layer.scoped_outer(UpdateKind::$kind) {
                        let deferred = child.layer.outer(UpdateKind::$kind) || child.$field.deferred();
                        let mount = Mount { node: child.clone(), list: |r| &r.$field.list, deferred };
                        self.$field.list.add(id, Pred::All, Step::Router(mount));
                    }
                )*
            }

            /// Adds a plugin's part with `add` to the list of `scope`, or of every kind.
            #[cfg(feature = "plugins")]
            pub(crate) fn surround(&mut self, scope: Option<UpdateKind>, add: impl Fn(&mut Around)) {
                $(
                    if scope.is_none_or(|kind| kind == UpdateKind::$kind) {
                        add(Arc::make_mut(self.$field.plugins.get_or_insert_default()));
                    }
                )*
            }

            /// Sets the group, or `stop`, of the included router `id`, in every kind it is in.
            pub(crate) fn configure_mount(&mut self, id: u32, group: Option<i32>, stop: bool) {
                $(self.$field.configure(id, group, stop);)*
            }

            /// Takes the included router `id` out, here or in an included router.
            pub(crate) fn unmount(&mut self, id: u32) -> bool {
                let mut removed = false;
                $(removed |= self.$field.remove_deep(id, &|r| r.unmount(id));)*
                removed
            }

            /// Every route by kind, each in the order it runs, an included router's in its place; then the
            /// unhandled-update handlers, the raw handlers and the hooks.
            pub(crate) fn list(&self) -> Vec<HandlerInfo> {
                let mut list = Vec::new();
                $(self.$field.describe(UpdateKind::$kind, &mut list);)*
                self.unhandled.describe(UpdateKind::Unhandled, &mut list);
                list.extend(self.raw.iter().map(|(id, _)| HandlerInfo::new(UpdateKind::Raw, *id, None, false)));
                self.hooks.describe(&mut list);
                list
            }

            /// `Break` with whether a handler took the update, once one of these routes had handlers for it.
            fn route(
                &self,
                $client: &Client,
                update: base::Update,
                $entities: &Entities,
                tasks: &mut Tasks,
            ) -> ControlFlow<bool, base::Update> {
                let $me = || $client.0.me.lock().unwrap().clone();
                match update {
                    $($(base::Update::$variant($u) if !self.$field.is_empty() => {
                        let item: Option<$ty> = $parse.into();
                        ControlFlow::Break(match item {
                            Some(item) => self.$field.finish(UpdateKind::$kind, tasks, &$me(), PARSED, item),
                            None => false,
                        })
                    })*)*
                    update => ControlFlow::Continue(update),
                }
            }
        }

        impl crate::handlers::Router {
            $(
                #[doc = concat!(
                    "Registers a handler on this router, as [`Client::", stringify!($on), "`](crate::Client::",
                    stringify!($on), ") does on the client: it runs for the updates that pass `filter` and reach this ",
                    "router. Returns a [`RouteRef`](crate::handlers::RouteRef) that sets its group within this router, ",
                    "makes it stop later groups, or gives its id."
                )]
                pub fn $on<F, Fut, R>(&mut self, filter: Filter<$ty>, f: F) -> crate::handlers::RouteRef<'_>
                where
                    F: Fn($ty) -> Fut + Send + Sync + 'static,
                    Fut: Future<Output = crate::Result<R>> + Send + 'static,
                {
                    self.$field().route(filter, Target::Call(callback(f)))
                }

                $(#[$doc])*
                ///
                /// This router's side of that kind: handlers that take values from the update's context, and a filter
                /// or middleware for this kind alone.
                pub fn $field(&mut self) -> crate::handlers::Observer<'_, $ty> {
                    crate::handlers::Observer::new(&mut self.0, UpdateKind::$kind, |r| &mut r.$field)
                }
            )*
        }
    };
}

update_kinds! {
    |client, entities, me|
    // Messages and plain callback queries are pre-filtered on `Facts` in `dispatch`, before they are parsed.
    /// New messages: [`on_message`](crate::Client::on_message).
    message / on_message: Message => Message {}
    /// Edited messages: [`on_edited_message`](crate::Client::on_edited_message).
    edited_message / on_edited_message: EditedMessage => Message {}
    /// Presses of inline keyboard buttons: [`on_callback_query`](crate::Client::on_callback_query).
    callback_query / on_callback_query: CallbackQuery => CallbackQuery {
        UpdateEphemeralBotCallbackQuery(u) => CallbackQuery::parse_ephemeral(client, *u, entities),
        UpdateInlineBotCallbackQuery(u) => CallbackQuery::parse_inline(client, *u, entities),
        UpdateBusinessBotCallbackQuery(u) => CallbackQuery::parse_business(client, *u, entities),
    }
    /// Queries from widgets: [`on_widget_query`](crate::Client::on_widget_query).
    widget_query / on_widget_query: WidgetQuery => WidgetQuery {
        UpdateBotWidgetQuery(u) => WidgetQuery::parse(client, &u, entities),
        UpdateInlineBotWidgetQuery(u) => WidgetQuery::parse_inline(client, *u, entities),
    }
    /// Queries from shared widget copies: [`on_shared_widget_query`](crate::Client::on_shared_widget_query).
    shared_widget_query / on_shared_widget_query: SharedWidgetQuery => SharedWidgetQuery {
        UpdateBotWidgetCopyQuery(u) => SharedWidgetQuery::parse(client, &u, entities),
    }
    /// Changes to widget data: [`on_widget_data_updated`](crate::Client::on_widget_data_updated).
    widget_data_updated / on_widget_data_updated: WidgetDataUpdated => WidgetDataUpdated {
        UpdateMessageWidgetData(u) => WidgetDataUpdated::parse(client, &u, entities),
    }
    /// Queries typed after the bot's username: [`on_inline_query`](crate::Client::on_inline_query).
    inline_query / on_inline_query: InlineQuery => InlineQuery {
        UpdateBotInlineQuery(u) => InlineQuery::parse(client, &u, entities),
    }
    /// Inline results a user picked: [`on_chosen_inline_result`](crate::Client::on_chosen_inline_result).
    chosen_inline_result / on_chosen_inline_result: ChosenInlineResult => ChosenInlineResult {
        UpdateBotInlineSend(u) => ChosenInlineResult::parse(client, &u, entities),
    }
    /// Requests to join a chat: [`on_chat_join_request`](crate::Client::on_chat_join_request).
    chat_join_request / on_chat_join_request: ChatJoinRequest => ChatJoinRequest {
        UpdateBotChatInviteRequester(u) => ChatJoinRequest::parse(client, &u, entities),
    }
    /// Messages sent through the bot in chats it isn't in: [`on_guest_message`](crate::Client::on_guest_message).
    guest_message / on_guest_message: GuestMessage => GuestMessage {
        UpdateBotGuestChatQuery(u) => GuestMessage::parse(client, *u, entities),
    }
    /// Changes to Star subscriptions to the bot:
    /// [`on_bot_subscription_updated`](crate::Client::on_bot_subscription_updated).
    bot_subscription_updated / on_bot_subscription_updated: BotSubscriptionUpdated => BotSubscriptionUpdated {
        UpdateBotStarsSubscription(u) => BotSubscriptionUpdated::parse(client, &u, entities),
    }
    // A private chat's typing update may also be a stopped draft, so `dispatch` routes it to both kinds.
    /// Streamed message drafts that were stopped:
    /// [`on_message_generation_stopped`](crate::Client::on_message_generation_stopped).
    message_generation_stopped / on_message_generation_stopped: MessageGenerationStopped => MessageGenerationStopped {}
    /// Typing and other activities shown in a chat: [`on_chat_action`](crate::Client::on_chat_action).
    chat_action / on_chat_action: ChatAction => ChatActionUpdated {
        UpdateChatUserTyping(u) => ChatActionUpdated::parse_chat(client, &u, entities),
        UpdateChannelUserTyping(u) => ChatActionUpdated::parse_channel(client, &u, entities),
    }
    /// Updates to bots this account manages: [`on_managed_bot`](crate::Client::on_managed_bot).
    managed_bot / on_managed_bot: ManagedBot => ManagedBotUpdated {
        UpdateManagedBot(u) => ManagedBotUpdated::parse(client, &u, entities),
    }
    /// New ephemeral messages: [`on_ephemeral_message`](crate::Client::on_ephemeral_message).
    ephemeral_message / on_ephemeral_message: EphemeralMessage => EphemeralMessage {
        UpdateNewEphemeralMessage(u) => EphemeralMessage::parse(client, u.message, entities),
    }
    /// Edited ephemeral messages: [`on_edited_ephemeral_message`](crate::Client::on_edited_ephemeral_message).
    edited_ephemeral_message / on_edited_ephemeral_message: EditedEphemeralMessage => EphemeralMessage {
        UpdateEditEphemeralMessage(u) => EphemeralMessage::parse(client, u.message, entities),
    }
    /// Deleted ephemeral messages: [`on_deleted_ephemeral_messages`](crate::Client::on_deleted_ephemeral_messages).
    deleted_ephemeral_messages / on_deleted_ephemeral_messages: DeletedEphemeralMessages => DeletedEphemeralMessages {
        UpdateDeleteEphemeralMessages(u) => DeletedEphemeralMessages::parse(client, *u, entities),
    }
    /// A user's or chat's reactions to a message changed: [`on_message_reaction`](crate::Client::on_message_reaction).
    message_reaction / on_message_reaction: MessageReaction => MessageReactionUpdated {
        UpdateBotMessageReaction(u) => MessageReactionUpdated::parse(client, &u, entities),
    }
    /// Anonymous reaction counts on a message changed:
    /// [`on_message_reaction_count`](crate::Client::on_message_reaction_count).
    message_reaction_count / on_message_reaction_count: MessageReactionCount => MessageReactionCountUpdated {
        UpdateBotMessageReactions(u) => MessageReactionCountUpdated::parse(client, &u, entities),
    }
    /// The reactions on a message changed, as user accounts see them:
    /// [`on_reactions`](crate::Client::on_reactions).
    reactions / on_reactions: Reactions => ReactionsUpdated {
        UpdateMessageReactions(u) => ReactionsUpdated::parse(client, &u, entities),
    }
    /// A business connection of the bot changed: [`on_business_connection`](crate::Client::on_business_connection).
    business_connection / on_business_connection: BusinessConnection => BusinessConnection {
        UpdateBotBusinessConnect(u) => BusinessConnection::parse(client, u.connection, entities),
    }
    /// New messages through a business connection: [`on_business_message`](crate::Client::on_business_message).
    business_message / on_business_message: BusinessMessage => Message {}
    /// Edited messages through a business connection:
    /// [`on_edited_business_message`](crate::Client::on_edited_business_message).
    edited_business_message / on_edited_business_message: EditedBusinessMessage => Message {}
    /// Messages deleted through a business connection:
    /// [`on_deleted_business_messages`](crate::Client::on_deleted_business_messages).
    deleted_business_messages / on_deleted_business_messages: DeletedBusinessMessages => DeletedBusinessMessages {
        UpdateBotDeleteBusinessMessage(u) => DeletedBusinessMessages::parse(client, *u, entities),
    }
    /// Shipping queries for invoices with a flexible price: [`on_shipping_query`](crate::Client::on_shipping_query).
    shipping_query / on_shipping_query: ShippingQuery => ShippingQuery {
        UpdateBotShippingQuery(u) => ShippingQuery::parse(client, &u, entities),
    }
    /// Queries sent before a payment completes: [`on_pre_checkout_query`](crate::Client::on_pre_checkout_query).
    pre_checkout_query / on_pre_checkout_query: PreCheckoutQuery => PreCheckoutQuery {
        UpdateBotPrecheckoutQuery(u) => PreCheckoutQuery::parse(client, &u, entities),
    }
    /// Purchases of paid media: [`on_purchased_paid_media`](crate::Client::on_purchased_paid_media).
    purchased_paid_media / on_purchased_paid_media: PurchasedPaidMedia => PurchasedPaidMedia {
        UpdateBotPurchasedPaidMedia(u) => PurchasedPaidMedia::parse(client, &u, entities),
    }
    // One boost update parses into either kind, so `dispatch` routes both.
    /// Boosts added to or changed in a chat: [`on_chat_boost`](crate::Client::on_chat_boost).
    chat_boost / on_chat_boost: ChatBoost => ChatBoostUpdated {}
    /// Boosts removed from a chat: [`on_removed_chat_boost`](crate::Client::on_removed_chat_boost).
    removed_chat_boost / on_removed_chat_boost: RemovedChatBoost => ChatBoostRemoved {}
    // A member update goes to exactly one of these, depending on whose membership changed; `dispatch` routes both.
    /// Another member's status in a chat changed: [`on_chat_member_updated`](crate::Client::on_chat_member_updated).
    chat_member_updated / on_chat_member_updated: ChatMemberUpdated => ChatMemberUpdated {}
    /// This account's own membership changed: [`on_my_chat_member`](crate::Client::on_my_chat_member).
    my_chat_member / on_my_chat_member: MyChatMember => ChatMemberUpdated {}
    /// A poll's results changed or it closed: [`on_poll`](crate::Client::on_poll).
    poll / on_poll: Poll => PollUpdated {
        UpdateMessagePoll(u) => PollUpdated::parse(client, &u, entities),
    }
    /// Votes in a poll: [`on_poll_answer`](crate::Client::on_poll_answer).
    poll_answer / on_poll_answer: PollAnswer => PollAnswer {
        UpdateMessagePollVote(u) => PollAnswer::parse(client, *u, entities),
    }
    /// Deleted messages: [`on_deleted_messages`](crate::Client::on_deleted_messages).
    deleted_messages / on_deleted_messages: DeletedMessages => DeletedMessages {
        UpdateDeleteMessages(u) => DeletedMessages::parse(client, *u),
        UpdateDeleteChannelMessages(u) => DeletedMessages::parse_channel(client, *u, entities),
    }
    /// Messages pinned or unpinned in a chat: [`on_pinned_messages`](crate::Client::on_pinned_messages).
    pinned_messages / on_pinned_messages: PinnedMessages => PinnedMessagesUpdated {
        UpdatePinnedMessages(u) => PinnedMessagesUpdated::parse(client, *u, entities),
        UpdatePinnedChannelMessages(u) => PinnedMessagesUpdated::parse_channel(client, *u, entities),
    }
    /// Read receipts: [`on_read_history`](crate::Client::on_read_history).
    read_history / on_read_history: ReadHistory => ReadHistoryUpdated {
        UpdateReadHistoryInbox(u) => ReadHistoryUpdated::parse_inbox(client, &u, entities),
        UpdateReadHistoryOutbox(u) => ReadHistoryUpdated::parse_outbox(client, &u, entities),
        UpdateReadChannelInbox(u) => ReadHistoryUpdated::parse_channel_inbox(client, &u, entities),
        UpdateReadChannelOutbox(u) => ReadHistoryUpdated::parse_channel_outbox(client, &u, entities),
        UpdateReadChannelDiscussionInbox(u) => ReadHistoryUpdated::parse_thread_inbox(client, &u, entities),
        UpdateReadChannelDiscussionOutbox(u) => ReadHistoryUpdated::parse_thread_outbox(client, &u, entities),
    }
    /// The number of pending join requests in a chat changed:
    /// [`on_pending_join_requests`](crate::Client::on_pending_join_requests).
    pending_join_requests / on_pending_join_requests: PendingJoinRequests => PendingJoinRequestsUpdated {
        UpdatePendingJoinRequests(u) => PendingJoinRequestsUpdated::parse(client, &u, entities),
    }
    /// A user's online status changed: [`on_user_status`](crate::Client::on_user_status).
    user_status / on_user_status: UserStatus => UserStatusUpdated {
        UpdateUserStatus(u) => UserStatusUpdated::parse(client, &u, entities),
    }
    /// This account's TON wallet state changed: [`on_ton_wallet_state`](crate::Client::on_ton_wallet_state).
    ton_wallet_state / on_ton_wallet_state: TonWalletState => TonWalletState {
        UpdateWalletState(u) => TonWalletState::parse(client, &u.state),
    }
    /// This account's Stars balance changed: [`on_stars_balance`](crate::Client::on_stars_balance).
    stars_balance / on_stars_balance: StarsBalance => StarsBalanceUpdated {
        UpdateStarsBalance(u) => StarsBalanceUpdated::parse(client, &u),
    }
    // A deleted story parses to `None`, so it never reaches a handler.
    /// Stories, apart from deleted ones: [`on_story`](crate::Client::on_story).
    story / on_story: Story => Story {
        UpdateStory(u) => {
            let u = *u;
            Story::parse(client, &u.peer, u.story, entities)
        }
    }
    /// Speech-to-text results for voice and video notes, step by step:
    /// [`on_transcription`](crate::Client::on_transcription).
    transcription / on_transcription: Transcription => TranscriptionUpdated {
        UpdateTranscribedAudio(u) => TranscriptionUpdated::parse(client, &u, entities),
    }
    /// Logins to this account from a new device, and their confirmations:
    /// [`on_new_login`](crate::Client::on_new_login).
    new_login / on_new_login: NewLogin => NewLogin {
        UpdateNewAuthorization(u) => NewLogin::parse(client, &u),
    }
    /// Notices from Telegram itself: [`on_service_notification`](crate::Client::on_service_notification).
    service_notification / on_service_notification: ServiceNotification => ServiceNotification {
        UpdateServiceNotification(u) => ServiceNotification::parse(client, &u, entities),
    }
    /// Drafts saved or cleared on any of the account's devices: [`on_draft`](crate::Client::on_draft).
    draft / on_draft: Draft => DraftUpdated {
        UpdateDraftMessage(u) => DraftUpdated::parse(client, &u, entities),
    }
}

impl Update {
    /// The typed events `dispatch` routes by hand. `None` for the other updates, and for those that don't parse.
    fn by_hand(client: &Client, update: base::Update, entities: &Entities) -> Option<Update> {
        use base::Update as U;
        let message = |mut raw: base::Message| {
            if let base::Message::Message(m) = &mut raw {
                Message::fill_rich_text(m);
            }
            Message::from_raw(client, raw, entities)
        };
        let business = |raw: base::Message, connection_id: String, reply_to: Option<base::Message>| {
            let mut message = message(raw)?;
            message.set_business(client, connection_id, reply_to, entities);
            Some(Box::new(message))
        };
        let member = |user_id: i64, item: ChatMemberUpdated| {
            if user_id == client.0.me.lock().unwrap().id {
                Update::MyChatMember(Box::new(item))
            } else {
                Update::ChatMemberUpdated(Box::new(item))
            }
        };
        Some(match update {
            U::UpdateNewMessage(u) => Update::Message(Box::new(message(u.message)?)),
            U::UpdateNewChannelMessage(u) => Update::Message(Box::new(message(u.message)?)),
            U::UpdateEditMessage(u) => Update::EditedMessage(Box::new(message(u.message)?)),
            U::UpdateEditChannelMessage(u) => Update::EditedMessage(Box::new(message(u.message)?)),
            U::UpdateBotCallbackQuery(u) => Update::CallbackQuery(Box::new(CallbackQuery::parse(client, &u, entities))),
            U::UpdateBotNewBusinessMessage(u) => {
                let u = *u;
                Update::BusinessMessage(business(u.message, u.connection_id, u.reply_to_message)?)
            }
            U::UpdateBotEditBusinessMessage(u) => {
                let u = *u;
                Update::EditedBusinessMessage(business(u.message, u.connection_id, u.reply_to_message)?)
            }
            U::UpdateBotChatBoost(u) => match BoostUpdate::parse(client, *u, entities)? {
                BoostUpdate::Updated(item) => Update::ChatBoost(Box::new(item)),
                BoostUpdate::Removed(item) => Update::RemovedChatBoost(Box::new(item)),
            },
            U::UpdateChannelParticipant(u) => member(u.user_id, ChatMemberUpdated::parse_channel(client, *u, entities)),
            U::UpdateChatParticipant(u) => member(u.user_id, ChatMemberUpdated::parse_chat(client, *u, entities)),
            U::UpdateBotStopped(u) => {
                let me = client.0.me.lock().unwrap().clone();
                Update::MyChatMember(Box::new(ChatMemberUpdated::parse_bot_stopped(client, &me, &u, entities)))
            }
            // A stopped draft is the rarer reading of a typing update, so it wins when both parse.
            U::UpdateUserTyping(u) => match MessageGenerationStopped::parse(client, &u, entities) {
                Some(item) => Update::MessageGenerationStopped(Box::new(item)),
                None => Update::ChatAction(Box::new(ChatActionUpdated::parse_user(client, &u, entities)?)),
            },
            _ => return None,
        })
    }
}

impl Router {
    /// A new id for a route registered here; see the free function `next_id`.
    pub(crate) fn next_id(&mut self) -> u32 {
        next_id()
    }

    /// Sets the group, or `stop`, of a route or an included router.
    pub(crate) fn configure_registered(&mut self, handler: Registered, group: Option<i32>, stop: bool) {
        match handler {
            Registered::Route(kind, id) => self.configure(kind, id, group, stop),
            Registered::Router(id) => self.configure_mount(id, group, stop),
            Registered::Listener(_) => {}
        }
    }

    pub(crate) fn dispatch(&self, client: &Client, update: base::Update, entities: &Arc<Entities>, tasks: &mut Tasks) {
        client.0.caches.observe(&update, entities);
        client.0.handlers.transcriptions.feed(&update);
        // Called here, in arrival order, before each future is spawned: `on_raw_update` promises it.
        for (_, callback) in &self.raw {
            let raw = RawUpdate { update: update.clone(), entities: entities.clone() };
            if let Some(future) = guard(&tasks.events, UpdateKind::Raw, None, || callback(client.clone(), raw)) {
                tasks.raw(future);
            }
        }
        // Kept only for an `on_unhandled_update` handler that may want it. A walk that goes on in an update's task
        // takes it, to decide there; otherwise it is decided here.
        tasks.fallback = self.may_go_unhandled(client, &update, entities).then(|| Fallback {
            unhandled: self.unhandled.list.clone(),
            update: update.clone(),
            entities: entities.clone(),
        });
        let handled = self.deliver(client, update, entities, tasks);
        let Some(fallback) = tasks.fallback.take() else { return };
        if handled {
            return;
        }
        let me = client.0.me.lock().unwrap().clone();
        let item = Update::parse(client, fallback.update, entities);
        self.unhandled.finish(UpdateKind::Unhandled, tasks, &me, PARSED, item);
    }

    /// Whether an `on_unhandled_update` handler could take the update. A message or a button press is told by its raw
    /// facts, so only one a filter wants is copied for it.
    fn may_go_unhandled(&self, client: &Client, update: &base::Update, entities: &Entities) -> bool {
        let message = match update {
            _ if self.unhandled.is_empty() => return false,
            base::Update::UpdateNewMessage(u) => &u.message,
            base::Update::UpdateNewChannelMessage(u) => &u.message,
            base::Update::UpdateEditMessage(u) => &u.message,
            base::Update::UpdateEditChannelMessage(u) => &u.message,
            base::Update::UpdateBotCallbackQuery(u) => {
                let me = client.0.me.lock().unwrap().clone();
                return self.unhandled.scan(&Facts::callback(u, PeerKinds::callback(u, entities), &me)).is_some();
            }
            _ => return true,
        };
        // An empty text may be a rich message's, which is only filled in on the way to the handlers.
        if matches!(message, base::Message::Message(m) if m.message.is_empty()) {
            return true;
        }
        let me = client.0.me.lock().unwrap().clone();
        self.unhandled.scan(&Facts::message(message, PeerKinds::message(message, entities), &me)).is_some()
    }

    /// Hands an update to the listeners and the typed handlers; `true` if one of them took it.
    fn deliver(&self, client: &Client, update: base::Update, entities: &Entities, tasks: &mut Tasks) -> bool {
        use base::Update as U;
        let update = if client.0.handlers.listeners.callbacks.waiting() {
            match self.listen_callback(client, update, entities, tasks) {
                ControlFlow::Break(handled) => return handled,
                ControlFlow::Continue(update) => update,
            }
        } else {
            update
        };
        let update = match self.route(client, update, entities, tasks) {
            ControlFlow::Break(handled) => return handled,
            ControlFlow::Continue(update) => update,
        };
        let me = || client.0.me.lock().unwrap().clone();
        match update {
            U::UpdateNewMessage(u) => self.message.run(UpdateKind::Message, tasks, client, u.message, entities),
            U::UpdateNewChannelMessage(u) => self.message.run(UpdateKind::Message, tasks, client, u.message, entities),
            U::UpdateEditMessage(u) => {
                self.edited_message.run(UpdateKind::EditedMessage, tasks, client, u.message, entities)
            }
            U::UpdateEditChannelMessage(u) => {
                self.edited_message.run(UpdateKind::EditedMessage, tasks, client, u.message, entities)
            }
            U::UpdateBotCallbackQuery(u) if !self.callback_query.is_empty() => {
                let (me, kinds) = (me(), PeerKinds::callback(&u, entities));
                let facts = Facts::callback(&u, kinds, &me);
                let glance = Glance::press(client, &facts, &u);
                let scan = match self.callback_query.gated_scan(&tasks.events, &facts, glance) {
                    ControlFlow::Break(handled) => return handled,
                    ControlFlow::Continue(scan) => scan,
                };
                let query = CallbackQuery::parse(client, &u, entities);
                self.callback_query.finish(UpdateKind::CallbackQuery, tasks, &me, scan, query)
            }
            U::UpdateBotNewBusinessMessage(u) => {
                let (kind, u) = (UpdateKind::BusinessMessage, *u);
                let business = Some((u.connection_id, u.reply_to_message));
                self.business_message.run_business(kind, tasks, client, u.message, entities, business)
            }
            U::UpdateBotEditBusinessMessage(u) => {
                let (kind, u) = (UpdateKind::EditedBusinessMessage, *u);
                let business = Some((u.connection_id, u.reply_to_message));
                self.edited_business_message.run_business(kind, tasks, client, u.message, entities, business)
            }
            U::UpdateBotChatBoost(u) if !self.chat_boost.is_empty() || !self.removed_chat_boost.is_empty() => {
                match BoostUpdate::parse(client, *u, entities) {
                    Some(BoostUpdate::Updated(item)) => {
                        self.chat_boost.finish(UpdateKind::ChatBoost, tasks, &me(), PARSED, item)
                    }
                    Some(BoostUpdate::Removed(item)) => {
                        self.removed_chat_boost.finish(UpdateKind::RemovedChatBoost, tasks, &me(), PARSED, item)
                    }
                    None => false,
                }
            }
            U::UpdateChannelParticipant(u) => {
                self.member_update(tasks, &me(), u.user_id, || ChatMemberUpdated::parse_channel(client, *u, entities))
            }
            U::UpdateChatParticipant(u) => {
                self.member_update(tasks, &me(), u.user_id, || ChatMemberUpdated::parse_chat(client, *u, entities))
            }
            U::UpdateBotStopped(u) => {
                let me = me();
                self.member_update(tasks, &me, me.id, || {
                    ChatMemberUpdated::parse_bot_stopped(client, &me, &u, entities)
                })
            }
            U::UpdateUserTyping(u) => {
                let mut handled = false;
                if !self.message_generation_stopped.is_empty() {
                    if let Some(item) = MessageGenerationStopped::parse(client, &u, entities) {
                        let kind = UpdateKind::MessageGenerationStopped;
                        handled |= self.message_generation_stopped.finish(kind, tasks, &me(), PARSED, item);
                    }
                }
                if !self.chat_action.is_empty() {
                    if let Some(item) = ChatActionUpdated::parse_user(client, &u, entities) {
                        handled |= self.chat_action.finish(UpdateKind::ChatAction, tasks, &me(), PARSED, item);
                    }
                }
                handled
            }
            _ => false,
        }
    }

    /// Offers any callback query to the listeners, then the handlers: `Break` with whether one took it, or
    /// `Continue` with any other update.
    fn listen_callback(
        &self,
        client: &Client,
        update: base::Update,
        entities: &Entities,
        tasks: &mut Tasks,
    ) -> ControlFlow<bool, base::Update> {
        use base::Update as U;
        let query = match update {
            U::UpdateBotCallbackQuery(u) => CallbackQuery::parse(client, &u, entities),
            U::UpdateInlineBotCallbackQuery(u) => CallbackQuery::parse_inline(client, *u, entities),
            U::UpdateBusinessBotCallbackQuery(u) => CallbackQuery::parse_business(client, *u, entities),
            U::UpdateEphemeralBotCallbackQuery(u) => CallbackQuery::parse_ephemeral(client, *u, entities),
            update => return ControlFlow::Continue(update),
        };
        ControlFlow::Break(self.offer_callback(client, query, tasks))
    }

    /// The listeners, then the handlers, get a callback query; `true` if one of them took it.
    fn offer_callback(&self, client: &Client, query: CallbackQuery, tasks: &mut Tasks) -> bool {
        let me = client.0.me.lock().unwrap().clone();
        let kind = UpdateKind::CallbackQuery;
        match client.0.handlers.listeners.callbacks.offer(query, &me) {
            Offer::Claimed => true,
            Offer::Call(callback, query) => {
                tasks.run(kind, query, callback);
                true
            }
            Offer::Unclaimed(query) if !self.callback_query.is_empty() => {
                self.callback_query.finish(kind, tasks, &me, PARSED, query)
            }
            Offer::Unclaimed(_) => false,
            Offer::Stranger(query, alert) => {
                let answer = callback(move |query: CallbackQuery| {
                    let alert = alert.clone();
                    async move { query.answer().text(&*alert).alert().await }
                });
                tasks.run(kind, query, answer);
                true
            }
        }
    }

    /// Routes again what listeners gave back, in the order they gave it, as if it had just arrived.
    pub(crate) fn redeliver(&self, client: &Client, tasks: &mut Tasks) {
        let listeners = &client.0.handlers.listeners;
        for back in listeners.messages.take_returned() {
            self.message.redeliver(tasks, client, back.item, back.evicted);
        }
        // Callback queries are never held, so none was pushed out of a hold.
        for back in listeners.callbacks.take_returned() {
            self.offer_callback(client, back.item, tasks);
        }
    }

    /// `true` if a handler took the member update.
    fn member_update(
        &self,
        tasks: &mut Tasks,
        me: &Me,
        user_id: i64,
        parse: impl FnOnce() -> ChatMemberUpdated,
    ) -> bool {
        let (handlers, kind) = if user_id == me.id {
            (&self.my_chat_member, UpdateKind::MyChatMember)
        } else {
            (&self.chat_member_updated, UpdateKind::ChatMemberUpdated)
        };
        !handlers.is_empty() && handlers.finish(kind, tasks, me, PARSED, parse())
    }
}

#[derive(Default)]
pub(crate) struct Routes {
    router: RwLock<Arc<Router>>,
    generation: AtomicU64,
    pub(crate) listeners: Listeners,
    /// The pending `transcribe_audio` calls, which `dispatch` hands transcription updates to.
    pub(crate) transcriptions: Transcriptions,
}

impl Routes {
    pub(crate) fn add<R>(&self, f: impl FnOnce(&mut Router) -> R) -> R {
        let mut router = self.router.write().unwrap();
        let result = f(Arc::make_mut(&mut router));
        self.generation.fetch_add(1, Ordering::Release);
        result
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub(crate) fn current(&self) -> Arc<Router> {
        self.router.read().unwrap().clone()
    }

    /// Takes every route, hook and callback out, for the caller to drop: dropping one can drop the last `Client`,
    /// which must not happen under this lock.
    pub(crate) fn take(&self) -> Arc<Router> {
        let mut router = self.router.write().unwrap_or_else(PoisonError::into_inner);
        self.generation.fetch_add(1, Ordering::Release);
        std::mem::take(&mut *router)
    }

    /// A route, an included router or a next-step handler. Only a route change makes running dispatchers take a new
    /// router.
    pub(crate) fn remove(&self, handler: HandlerId) -> bool {
        match handler.0 {
            Registered::Route(kind, id) => self.add(|r| r.remove(kind, id)),
            Registered::Router(id) => self.add(|r| r.unmount(id)),
            Registered::Listener(id) => self.listeners.remove(id),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    use tokio::sync::Semaphore;

    use super::*;
    use crate::dispatcher::listeners::tests::{dispatch as dispatch_on, raw_inline_query, raw_query, until_waiting};
    use crate::enums::ClientEvent;
    use crate::errors::Error;
    use crate::filters;
    use crate::raw::{Serializable, functions, types};
    use crate::types::messages_and_media::ephemeral_message::tests::{channel, ephemeral};
    use crate::types::messages_and_media::message::tests::service;
    use crate::utils::{get_channel_id, get_peer};

    type Log = Arc<Mutex<Vec<&'static str>>>;

    fn record<T: Send + 'static>(log: &Log, name: &'static str) -> Callback<T> {
        let log = log.clone();
        callback(move |_: T| {
            log.lock().unwrap().push(name);
            async { Ok(()) }
        })
    }

    fn fail<T: Send + 'static>(log: &Log, name: &'static str) -> Callback<T> {
        let log = log.clone();
        callback(move |_: T| {
            log.lock().unwrap().push(name);
            async { Err::<(), _>(Error::Unexpected("guard")) }
        })
    }

    fn new_message(id: i32, out: bool) -> base::Update {
        let mut message = Message::bare(id, get_peer(1), 0);
        (message.out, message.message) = (out, "/start".into());
        let message = base::Message::Message(Box::new(message));
        base::Update::UpdateNewMessage(Box::new(types::UpdateNewMessage { message, pts: 0, pts_count: 0 }))
    }

    fn inline_query() -> base::Update {
        base::Update::UpdateBotInlineQuery(Box::new(types::UpdateBotInlineQuery {
            query_id: 1,
            user_id: 1,
            query: "hi".into(),
            geo: None,
            peer_type: None,
            offset: String::new(),
        }))
    }

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    fn dispatch(router: &Router, update: base::Update) {
        let mut tasks = Tasks::default();
        tasks.on_error = router.on_error.clone();
        router.dispatch(&Client::offline(), update, &Arc::default(), &mut tasks);
    }

    fn router_of(client: &Client) -> Arc<Router> {
        client.0.handlers.current()
    }

    #[tokio::test]
    async fn routes_each_kind_to_its_own_list() {
        let log = Log::default();
        let mut router = Router::default();
        router.message.push(1, filters::all(), record(&log, "message"));
        router.edited_message.push(2, filters::all(), record(&log, "edited"));
        router.inline_query.push(3, filters::all(), record(&log, "inline"));
        router.raw.push((4, record_raw(&log)));
        dispatch(&router, new_message(1, false));
        dispatch(&router, inline_query());
        settle().await;
        let mut seen = log.lock().unwrap().clone();
        seen.sort_unstable();
        assert_eq!(seen, ["inline", "message", "raw", "raw"]);
    }

    fn record_raw(log: &Log) -> RawCallback {
        let log = log.clone();
        Arc::new(move |_, _| {
            log.lock().unwrap().push("raw");
            Box::pin(async { Ok(()) })
        })
    }

    #[tokio::test]
    async fn remove_drops_only_that_route() {
        let log = Log::default();
        let mut router = Router::default();
        router.message.push(1, filters::all(), record(&log, "first"));
        router.message.push(2, filters::all(), record(&log, "second"));
        router.raw.push((3, record_raw(&log)));
        assert!(!router.remove(UpdateKind::EditedMessage, 1));
        assert!(router.remove(UpdateKind::Message, 1));
        assert!(!router.remove(UpdateKind::Message, 1));
        dispatch(&router, new_message(1, false));
        settle().await;
        let mut seen = log.lock().unwrap().clone();
        seen.sort_unstable();
        assert_eq!(seen, ["raw", "second"]);

        assert!(router.remove(UpdateKind::Raw, 3));
        log.lock().unwrap().clear();
        dispatch(&router, new_message(2, false));
        settle().await;
        assert_eq!(*log.lock().unwrap(), ["second"]);
    }

    #[tokio::test]
    async fn routes_ephemeral_updates_to_their_own_lists() {
        let log = Log::default();
        let mut router = Router::default();
        router.message.push(1, filters::all(), record(&log, "message"));
        router.ephemeral_message.push(2, filters::command("start"), record(&log, "ephemeral /start"));
        router.ephemeral_message.push(3, filters::all(), record(&log, "ephemeral"));
        router.edited_ephemeral_message.push(4, filters::all(), record(&log, "edited"));
        router.deleted_ephemeral_messages.push(5, filters::chat(get_channel_id(42)), record(&log, "deleted"));
        router.callback_query.push(6, filters::data("tap"), record(&log, "callback"));
        let new =
            |message| base::Update::UpdateNewEphemeralMessage(Box::new(types::UpdateNewEphemeralMessage { message }));
        dispatch(&router, new(ephemeral(false, Some(channel()))));
        dispatch(
            &router,
            base::Update::UpdateDeleteEphemeralMessages(Box::new(types::UpdateDeleteEphemeralMessages {
                peer: channel(),
                ids: vec![7],
            })),
        );
        dispatch(
            &router,
            base::Update::UpdateEphemeralBotCallbackQuery(Box::new(types::UpdateEphemeralBotCallbackQuery {
                query_id: 9,
                user_id: 1000,
                peer: None,
                msg_id: 7,
                data: b"tap".to_vec(),
                chat_instance: None,
                message: ephemeral(true, None),
            })),
        );
        settle().await;
        let mut seen = log.lock().unwrap().clone();
        seen.sort_unstable();
        assert_eq!(seen, ["callback", "deleted", "ephemeral"]);
    }

    #[tokio::test]
    async fn the_bots_own_membership_goes_only_to_my_chat_member() {
        let log = Log::default();
        let mut router = Router::default();
        router.chat_member_updated.push(1, filters::all(), record(&log, "member"));
        router.my_chat_member.push(2, filters::all(), record(&log, "mine"));
        // The offline client's own id is 0.
        let member = |user_id| {
            base::Update::UpdateChatParticipant(Box::new(types::UpdateChatParticipant {
                chat_id: 5,
                date: 1,
                actor_id: 7,
                user_id,
                prev_participant: None,
                new_participant: None,
                invite: None,
                qts: 1,
            }))
        };
        dispatch(&router, member(7));
        settle().await;
        assert_eq!(*log.lock().unwrap(), ["member"]);
        dispatch(&router, member(0));
        let stopped = types::UpdateBotStopped { user_id: 7, date: 1, stopped: true, qts: 2 };
        dispatch(&router, base::Update::UpdateBotStopped(Box::new(stopped)));
        settle().await;
        assert_eq!(*log.lock().unwrap(), ["member", "mine", "mine"]);
    }

    #[tokio::test]
    async fn wallet_state_update_reaches_on_ton_wallet_state() {
        let (client, seen) = (Client::offline(), Arc::new(Mutex::new(Vec::new())));
        let sink = seen.clone();
        client.on_ton_wallet_state(filters::all(), move |state| {
            sink.lock().unwrap().push((state.is_being_created, state.wallet_address));
            async { Ok(()) }
        });
        let state = base::WalletState::WalletStateEmpty(types::WalletStateEmpty { creating: true });
        let update = base::Update::UpdateWalletState(Box::new(types::UpdateWalletState { state }));
        dispatch(&router_of(&client), update);
        settle().await;
        assert_eq!(*seen.lock().unwrap(), [(true, None)]);
    }

    #[tokio::test]
    async fn widget_data_update_reaches_handler_through_chat_filter() {
        let (client, seen) = (Client::offline(), Arc::new(Mutex::new(Vec::new())));
        let sink = seen.clone();
        client.on_widget_data_updated(filters::chat(7), move |event| {
            sink.lock().unwrap().push((event.chat.id, event.message_id, event.public_data));
            async { Ok(()) }
        });
        let router = router_of(&client);
        for peer in [8, 7] {
            let update = types::UpdateMessageWidgetData {
                peer: get_peer(peer),
                msg_id: 42,
                public_data: Some("new".into()),
                public_data_hash: Some(123),
                chat_data: None,
                pts: 1,
                pts_count: 1,
            };
            dispatch(&router, base::Update::UpdateMessageWidgetData(Box::new(update)));
        }
        settle().await;
        assert_eq!(*seen.lock().unwrap(), [(7, 42, Some("new".into()))]);
    }

    #[tokio::test]
    async fn routes_member_poll_deletion_and_status_updates() {
        let log = Log::default();
        let mut router = Router::default();
        router.chat_member_updated.push(1, filters::chat(get_channel_id(42)), record(&log, "member"));
        router.poll.push(2, filters::all(), record(&log, "poll"));
        router.poll_answer.push(3, filters::user(7), record(&log, "answer"));
        router.deleted_messages.push(4, filters::chat(get_channel_id(42)), record(&log, "deleted"));
        router.user_status.push(5, filters::all(), record(&log, "status"));
        router.callback_query.push(6, filters::data("buy"), record(&log, "business callback"));
        let channel_member = types::UpdateChannelParticipant {
            via_chatlist: false,
            channel_id: 42,
            date: 1,
            actor_id: 7,
            user_id: 7,
            prev_participant: None,
            new_participant: None,
            invite: None,
            qts: 1,
        };
        dispatch(&router, base::Update::UpdateChannelParticipant(Box::new(channel_member)));
        let stopped = types::UpdateBotStopped { user_id: 7, date: 1, stopped: true, qts: 2 };
        dispatch(&router, base::Update::UpdateBotStopped(Box::new(stopped)));
        let results = base::PollResults::PollResults(Box::new(types::PollResults {
            min: false,
            has_unread_votes: false,
            can_view_stats: false,
            results: None,
            total_voters: None,
            recent_voters: None,
            solution: None,
            solution_entities: None,
            solution_media: None,
        }));
        let poll =
            types::UpdateMessagePoll { peer: None, msg_id: None, top_msg_id: None, poll_id: 9, poll: None, results };
        dispatch(&router, base::Update::UpdateMessagePoll(Box::new(poll)));
        let vote = types::UpdateMessagePollVote {
            poll_id: 9,
            peer: get_peer(7),
            options: vec![vec![0]],
            positions: vec![0],
            qts: 3,
        };
        dispatch(&router, base::Update::UpdateMessagePollVote(Box::new(vote)));
        let deleted = types::UpdateDeleteMessages { messages: vec![1], pts: 1, pts_count: 1 };
        dispatch(&router, base::Update::UpdateDeleteMessages(Box::new(deleted)));
        let deleted = types::UpdateDeleteChannelMessages { channel_id: 42, messages: vec![1], pts: 1, pts_count: 1 };
        dispatch(&router, base::Update::UpdateDeleteChannelMessages(Box::new(deleted)));
        let status = types::UpdateUserStatus { user_id: 7, status: base::UserStatus::UserStatusEmpty };
        dispatch(&router, base::Update::UpdateUserStatus(Box::new(status)));
        let business = |message| {
            base::Update::UpdateBusinessBotCallbackQuery(Box::new(types::UpdateBusinessBotCallbackQuery {
                query_id: 1,
                user_id: 7,
                connection_id: "conn".into(),
                message,
                reply_to_message: None,
                chat_instance: 3,
                data: Some(b"buy".to_vec()),
            }))
        };
        let message = Message::bare(5, get_peer(7), 0);
        dispatch(&router, business(base::Message::Message(Box::new(message))));
        settle().await;
        let mut seen = log.lock().unwrap().clone();
        seen.sort_unstable();
        assert_eq!(seen, ["answer", "business callback", "deleted", "member", "status"]);
    }

    #[tokio::test]
    async fn reaction_updates_reach_their_handlers_through_filters() {
        let (client, log) = (Client::offline(), Log::default());
        let chat = crate::utils::get_channel_id(42);
        let (reaction, other, count, late) = (log.clone(), log.clone(), log.clone(), log.clone());
        client.on_message_reaction(filters::user(8), move |_| {
            other.lock().unwrap().push("other user");
            async { Ok(()) }
        });
        client.on_message_reaction(filters::user(7) & filters::chat(chat), move |r| {
            if (r.chat.id, r.user.map(|u| u.id), r.message_id) == (chat, Some(7), 10) {
                reaction.lock().unwrap().push("reaction");
            }
            async { Ok(()) }
        });
        // Within a group the first match wins, so this one only runs if `.group(1)` reached its list.
        client
            .on_message_reaction_count(filters::all(), move |_| {
                late.lock().unwrap().push("count group 1");
                async { Ok(()) }
            })
            .group(1);
        client.on_message_reaction_count(filters::chat(chat), move |r| {
            if (r.chat.id, r.message_id) == (chat, 10) {
                count.lock().unwrap().push("count");
            }
            async { Ok(()) }
        });
        let router = router_of(&client);
        let update = types::UpdateBotMessageReaction {
            peer: get_peer(chat),
            msg_id: 10,
            date: 0,
            actor: get_peer(7),
            old_reactions: Vec::new(),
            new_reactions: Vec::new(),
            qts: 1,
        };
        dispatch(&router, base::Update::UpdateBotMessageReaction(Box::new(update)));
        let update = types::UpdateBotMessageReactions {
            peer: get_peer(chat),
            msg_id: 10,
            date: 0,
            reactions: Vec::new(),
            qts: 2,
        };
        dispatch(&router, base::Update::UpdateBotMessageReactions(Box::new(update)));
        settle().await;
        let mut seen = log.lock().unwrap().clone();
        seen.sort_unstable();
        assert_eq!(seen, ["count", "count group 1", "reaction"]);
    }

    #[tokio::test]
    async fn first_match_in_a_group_wins() {
        let log = Log::default();
        let mut router = Router::default();
        router.message.push(1, filters::outgoing(), record(&log, "outgoing"));
        router.message.push(2, filters::command("start"), record(&log, "start"));
        router.message.push(3, filters::all(), record(&log, "all"));
        dispatch(&router, new_message(1, false));
        settle().await;
        assert_eq!(*log.lock().unwrap(), ["start"]);
    }

    #[tokio::test]
    async fn every_group_gets_a_turn_in_ascending_order() {
        let (client, log) = (Client::offline(), Log::default());
        let (late, early, first) = (log.clone(), log.clone(), log.clone());
        client
            .on_message(filters::all(), move |_| {
                late.lock().unwrap().push("group 1");
                async { Ok(()) }
            })
            .group(1);
        client.on_message(filters::command("start"), move |_| {
            first.lock().unwrap().push("group 0");
            async { Ok(()) }
        });
        client
            .on_message(filters::all(), move |_| {
                early.lock().unwrap().push("group -1");
                async { Ok(()) }
            })
            .group(-1);
        dispatch(&router_of(&client), new_message(1, false));
        settle().await;
        assert_eq!(*log.lock().unwrap(), ["group -1", "group 0", "group 1"]);
    }

    #[tokio::test]
    async fn stop_keeps_later_groups_out() {
        let (client, log) = (Client::offline(), Log::default());
        let (guard, rest, other) = (log.clone(), log.clone(), log.clone());
        client.on_message(filters::all(), move |_| {
            rest.lock().unwrap().push("handler");
            async { Ok(()) }
        });
        client
            .on_message(filters::outgoing(), move |_| {
                other.lock().unwrap().push("outgoing");
                async { Ok(()) }
            })
            .group(-2)
            .stop();
        client
            .on_message(filters::command("start"), move |_| {
                guard.lock().unwrap().push("guard");
                async { Ok(()) }
            })
            .stop()
            .group(-1);
        dispatch(&router_of(&client), new_message(1, false));
        settle().await;
        assert_eq!(*log.lock().unwrap(), ["guard"]);
    }

    #[tokio::test]
    async fn an_error_stops_later_groups_and_reaches_on_error() {
        let (client, log) = (Client::offline(), Log::default());
        let errors = Arc::new(Mutex::new(Vec::new()));
        let seen = errors.clone();
        client.on_error(move |e| {
            seen.lock().unwrap().push((e.kind, e.chat_id, e.error.to_string()));
            async {}
        });
        client.0.handlers.add(|r| {
            let (a, b) = (r.next_id(), r.next_id());
            r.message.push(a, filters::all(), fail(&log, "guard"));
            r.message.push(b, filters::all(), record(&log, "late"));
            r.configure(UpdateKind::Message, b, Some(1), false);
        });
        let failing = log.clone();
        client.on_raw_update(move |_, _| {
            failing.lock().unwrap().push("raw");
            async { Err::<(), _>(Error::Unexpected("raw")) }
        });
        dispatch(&router_of(&client), new_message(1, false));
        settle().await;
        let mut ran = log.lock().unwrap().clone();
        ran.sort_unstable();
        assert_eq!(ran, ["guard", "raw"]);
        let mut errors = errors.lock().unwrap().clone();
        errors.sort_by_key(|e| e.1);
        let guard = Error::Unexpected("guard").to_string();
        let raw = Error::Unexpected("raw").to_string();
        assert_eq!(errors, [(UpdateKind::Raw, None, raw), (UpdateKind::Message, Some(1), guard)]);
    }

    async fn second_finishes_first(ordered: bool) -> bool {
        let (client, log) = (Client::offline(), Log::default());
        let gate = Arc::new(tokio::sync::Notify::new());
        let (wait, done) = (gate.clone(), log.clone());
        client.on_message(filters::all(), move |m| {
            let (wait, done) = (wait.clone(), done.clone());
            async move {
                if m.id == 1 {
                    wait.notified().await;
                }
                done.lock().unwrap().push(if m.id == 1 { "first" } else { "second" });
                Ok(())
            }
        });
        let (router, mut tasks) = (router_of(&client), Tasks::new(ordered, None));
        for id in [1, 2] {
            router.dispatch(&client, new_message(id, false), &Arc::default(), &mut tasks);
        }
        settle().await;
        gate.notify_one();
        settle().await;
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 2);
        log[0] == "second"
    }

    #[tokio::test]
    async fn ordered_runs_a_chat_in_arrival_order() {
        assert!(second_finishes_first(false).await);
        assert!(!second_finishes_first(true).await);
    }

    fn panics(events: &std::sync::mpsc::Receiver<ClientEvent>) -> Vec<(UpdateKind, Option<i64>, Option<String>)> {
        let panicked = |e| match e {
            ClientEvent::HandlerPanicked { kind, chat_id, message } => Some((kind, chat_id, message)),
            _ => None,
        };
        events.try_iter().filter_map(panicked).collect()
    }

    #[tokio::test]
    async fn a_panicking_handler_is_reported_and_frees_its_chat_and_slot() {
        let (client, log) = (Client::offline(), Log::default());
        let done = log.clone();
        client.on_message(filters::all(), move |m| {
            let done = done.clone();
            async move {
                tokio::task::yield_now().await;
                assert!(m.id != 1, "boom");
                done.lock().unwrap().push("second");
                Ok(())
            }
        });
        // One lane and one slot: the second update runs only once the panicked handler gave both back.
        let (router, mut tasks) = (router_of(&client), Tasks::new(true, Some(Arc::new(Semaphore::new(1)))));
        let events = tasks.events.record();
        for id in [1, 2] {
            router.dispatch(&client, new_message(id, false), &Arc::default(), &mut tasks);
        }
        settle().await;
        assert_eq!(*log.lock().unwrap(), ["second"]);
        assert_eq!(panics(&events), [(UpdateKind::Message, Some(1), Some("boom".to_owned()))]);
    }

    #[tokio::test]
    async fn a_panic_on_the_dispatcher_is_reported_and_the_update_goes_on() {
        let (client, log) = (Client::offline(), Log::default());
        client.on_raw_update(|_, _| -> std::future::Ready<crate::Result<()>> { panic!("raw boom") });
        let first = log.clone();
        client.on_raw_update(move |_, _| {
            first.lock().unwrap().push("raw");
            async { Ok(()) }
        });
        let filter = filters::create(|m: &Message| -> bool { panic!("filter {}", m.id) });
        client.on_message(filter, |_| async { Ok(()) });
        let after = log.clone();
        client
            .on_message(filters::all(), move |_| {
                after.lock().unwrap().push("message");
                async { Ok(()) }
            })
            .group(1);
        let (router, mut tasks) = (router_of(&client), Tasks::default());
        let events = tasks.events.record();
        router.dispatch(&client, new_message(1, false), &Arc::default(), &mut tasks);
        settle().await;
        let mut ran = log.lock().unwrap().clone();
        ran.sort_unstable();
        assert_eq!(ran, ["message", "raw"]);
        let raw = (UpdateKind::Raw, None, Some("raw boom".to_owned()));
        assert_eq!(panics(&events), [raw, (UpdateKind::Message, Some(1), Some("filter 1".to_owned()))]);
    }

    #[tokio::test]
    async fn the_cap_bounds_running_handlers() {
        let client = Client::offline();
        let (running, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (now, max) = (running.clone(), peak.clone());
        client.on_message(filters::all(), move |_| {
            let (now, max) = (now.clone(), max.clone());
            async move {
                max.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                tokio::task::yield_now().await;
                now.fetch_sub(1, Ordering::SeqCst);
                Ok(())
            }
        });
        let router = router_of(&client);
        let mut tasks = Tasks::new(false, Some(Arc::new(Semaphore::new(2))));
        for id in 0..6 {
            router.dispatch(&client, new_message(id, false), &Arc::default(), &mut tasks);
        }
        for _ in 0..10 {
            settle().await;
        }
        assert_eq!(peak.load(Ordering::SeqCst), 2);
        assert_eq!(running.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn closures_decide_on_the_parsed_message_in_their_group() {
        let log = Log::default();
        let mut router = Router::default();
        router.message.push(1, filters::command("start"), record(&log, "start"));
        router.message.push(2, filters::create(|m: &Message| m.text() == "/nope"), record(&log, "nope"));
        router.message.push(3, filters::private() & filters::create(|m: &Message| m.id == 1), record(&log, "one"));
        router.message.push(4, filters::all(), record(&log, "all"));
        router.configure(UpdateKind::Message, 2, Some(1), false);
        router.configure(UpdateKind::Message, 3, Some(1), false);
        router.configure(UpdateKind::Message, 4, Some(1), false);
        dispatch(&router, new_message(1, false));
        settle().await;
        assert_eq!(*log.lock().unwrap(), ["start", "one"]);
    }

    #[tokio::test]
    async fn service_filters_match_the_parsed_service_message() {
        let log = Log::default();
        let mut router = Router::default();
        let any = || filters::create(|_: &Message| true);
        router.message.push(1, filters::service() & any(), record(&log, "service"));
        router.message.push(2, !filters::service() & any(), record(&log, "not service"));
        router.message.push(3, filters::create(|_: &Message| false), record(&log, "closure"));
        router.message.push(4, filters::service(), record(&log, "after closure"));
        router.configure(UpdateKind::Message, 2, Some(1), false);
        router.configure(UpdateKind::Message, 3, Some(2), false);
        router.configure(UpdateKind::Message, 4, Some(2), false);
        let title = types::MessageActionChatEditTitle { title: "t".into() };
        let title = service(base::MessageAction::MessageActionChatEditTitle(Box::new(title)));
        let message = base::Message::MessageService(Box::new(title));
        let update = types::UpdateNewMessage { message, pts: 0, pts_count: 0 };
        dispatch(&router, base::Update::UpdateNewMessage(Box::new(update)));
        settle().await;
        assert_eq!(*log.lock().unwrap(), ["service", "after closure"]);
    }

    #[tokio::test]
    async fn rich_text_reaches_command_filters() {
        let log = Log::default();
        let mut router = Router::default();
        router.message.push(1, filters::command("start"), record(&log, "start"));
        let heading = base::RichText::TextPlain(Box::new(types::TextPlain { text: "/start".into() }));
        let blocks = vec![base::PageBlock::PageBlockHeading1(Box::new(types::PageBlockHeading1 { text: heading }))];
        let rich = types::RichMessage { rtl: false, part: false, blocks, photos: vec![], documents: vec![] };
        let mut raw = Message::bare(1, get_peer(1), 0);
        raw.rich_message = Some(base::RichMessage::RichMessage(Box::new(rich)));
        let parsed = Message::parse(&Client::offline(), Box::new(raw.clone()), &Entities::default());
        assert!(filters::command("start").check(&parsed));
        let update = types::UpdateNewMessage { message: base::Message::Message(Box::new(raw)), pts: 0, pts_count: 0 };
        dispatch(&router, base::Update::UpdateNewMessage(Box::new(update)));
        settle().await;
        assert_eq!(*log.lock().unwrap(), ["start"]);
    }

    #[test]
    fn message_filters_work_on_other_kinds() {
        let client = Client::offline();
        let entities = Entities::default();
        let base::Update::UpdateBotInlineQuery(raw) = inline_query() else { unreachable!() };
        let query = InlineQuery::parse(&client, &raw, &entities);
        assert_eq!((filters::text().check(&query), filters::user(1).check(&query)), (true, true));
        let base::Update::UpdateNewMessage(raw) = new_message(1, false) else { unreachable!() };
        let base::Message::Message(raw) = &raw.message else { unreachable!() };
        let message = Message::parse(&client, raw.clone(), &entities);
        assert_eq!((filters::text().check(&message), filters::private().check(&message)), (true, true));
    }

    fn spawn_listen<T: crate::handlers::Listenable>(
        client: &Client,
        criteria: impl FnOnce(crate::methods::Listen<'_, T>) -> crate::methods::Listen<'_, T> + Send + 'static,
    ) -> tokio::task::JoinHandle<crate::errors::Result<T>> {
        let client = client.clone();
        tokio::spawn(async move { criteria(client.listen::<T>()).await })
    }

    #[tokio::test]
    async fn a_listener_takes_the_message_before_every_group() {
        let (client, log) = (Client::offline(), Log::default());
        client.0.handlers.add(|r| {
            r.message.push(1, filters::all(), record(&log, "group -1"));
            r.message.push(2, filters::all(), record(&log, "group 0"));
            r.configure(UpdateKind::Message, 1, Some(-1), false);
            r.raw.push((3, record_raw(&log)));
        });
        let waiter = spawn_listen::<Message>(&client, |l| l.chat(1));
        until_waiting(&client.0.handlers.listeners.messages).await;
        dispatch_on(&client, new_message(7, false));
        settle().await;
        assert_eq!(waiter.await.unwrap().unwrap().id, 7);
        assert_eq!(*log.lock().unwrap(), ["raw"]);
    }

    #[tokio::test]
    async fn an_unmatched_message_still_reaches_handlers() {
        let (client, log) = (Client::offline(), Log::default());
        client.0.handlers.add(|r| r.message.push(1, filters::all(), record(&log, "handler")));
        let waiter = spawn_listen::<Message>(&client, |l| l.filter(filters::create(|m: &Message| m.text() == "yes")));
        until_waiting(&client.0.handlers.listeners.messages).await;
        dispatch_on(&client, new_message(7, false));
        settle().await;
        assert_eq!(*log.lock().unwrap(), ["handler"]);
        assert!(client.0.handlers.listeners.messages.waiting() && !waiter.is_finished());
        waiter.abort();
    }

    #[tokio::test]
    async fn listeners_see_messages_with_no_message_handlers() {
        let client = Client::offline();
        let waiter = spawn_listen::<Message>(&client, |l| l);
        until_waiting(&client.0.handlers.listeners.messages).await;
        dispatch_on(&client, new_message(7, false));
        assert_eq!(waiter.await.unwrap().unwrap().id, 7);
    }

    #[tokio::test]
    async fn every_callback_origin_reaches_callback_listeners() {
        let (client, log) = (Client::offline(), Log::default());
        client.0.handlers.add(|r| r.callback_query.push(1, filters::all(), record(&log, "handler")));
        let business = types::UpdateBusinessBotCallbackQuery {
            query_id: 1,
            user_id: 7,
            connection_id: "conn".into(),
            message: base::Message::Message(Box::new(Message::bare(5, get_peer(7), 0))),
            reply_to_message: None,
            chat_instance: 3,
            data: None,
        };
        let ephemeral = types::UpdateEphemeralBotCallbackQuery {
            query_id: 9,
            user_id: 1000,
            peer: None,
            msg_id: 7,
            data: b"tap".to_vec(),
            chat_instance: None,
            message: ephemeral(true, None),
        };
        let updates = [
            base::Update::UpdateBotCallbackQuery(Box::new(raw_query(7, 7, 2))),
            base::Update::UpdateInlineBotCallbackQuery(Box::new(raw_inline_query(7, 1))),
            base::Update::UpdateBusinessBotCallbackQuery(Box::new(business)),
            base::Update::UpdateEphemeralBotCallbackQuery(Box::new(ephemeral)),
        ];
        for (i, update) in updates.into_iter().enumerate() {
            let waiter = spawn_listen::<CallbackQuery>(&client, |l| l);
            until_waiting(&client.0.handlers.listeners.callbacks).await;
            dispatch_on(&client, update);
            let query = waiter.await.unwrap().unwrap();
            // Only the inline origin carries the id of the message the bot sent instead of a chat and message id.
            assert_eq!(query.inline_message_id().is_some(), i == 1, "origin {i}");
        }
        settle().await;
        assert!(log.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn edited_messages_never_reach_listeners() {
        let client = Client::offline();
        let waiter = spawn_listen::<Message>(&client, |l| l);
        until_waiting(&client.0.handlers.listeners.messages).await;
        let base::Update::UpdateNewMessage(new) = new_message(7, false) else { unreachable!() };
        let edit = types::UpdateEditMessage { message: new.message, pts: 0, pts_count: 0 };
        dispatch_on(&client, base::Update::UpdateEditMessage(Box::new(edit)));
        settle().await;
        assert!(client.0.handlers.listeners.messages.waiting() && !waiter.is_finished());
        waiter.abort();
    }

    #[tokio::test]
    async fn a_stranger_click_is_answered_and_skips_handlers() {
        let ((client, mut sent), log) = (Client::recording_raw(), Log::default());
        client.0.handlers.add(|r| r.callback_query.push(1, filters::all(), record(&log, "handler")));
        let waiter = spawn_listen::<CallbackQuery>(&client, |l| l.user(8).message_id(2));
        until_waiting(&client.0.handlers.listeners.callbacks).await;
        dispatch_on(&client, base::Update::UpdateBotCallbackQuery(Box::new(raw_query(9, 7, 2))));
        settle().await;
        let answer = functions::messages::SetBotCallbackAnswer {
            alert: true,
            query_id: 1,
            message: Some("You are not expected to click this button.".into()),
            url: None,
            cache_time: 0,
        };
        assert_eq!(sent.try_recv().expect("no answer sent"), answer.to_bytes());
        assert!(log.lock().unwrap().is_empty());
        assert!(!waiter.is_finished());
        waiter.abort();
    }

    #[tokio::test]
    async fn a_next_step_runs_through_tasks_in_order() {
        let (client, log) = (Client::offline(), Log::default());
        let gate = Arc::new(tokio::sync::Notify::new());
        let (held, handler_log) = (gate.clone(), log.clone());
        client.on_message(filters::all(), move |_| {
            let (held, log) = (held.clone(), handler_log.clone());
            async move {
                held.notified().await;
                log.lock().unwrap().push("handler");
                Ok(())
            }
        });
        let next_log = log.clone();
        let next = move |_: Message| {
            next_log.lock().unwrap().push("next");
            async { Ok(()) }
        };
        let mut tasks = Tasks::new(true, None);
        router_of(&client).dispatch(&client, new_message(1, false), &Arc::default(), &mut tasks);
        settle().await;
        client.register_next_step_handler(next).chat(1).await.unwrap();
        router_of(&client).dispatch(&client, new_message(2, false), &Arc::default(), &mut tasks);
        settle().await;
        assert!(log.lock().unwrap().is_empty(), "the next step overtook the running handler of its chat");
        gate.notify_one();
        settle().await;
        assert_eq!(*log.lock().unwrap(), ["handler", "next"]);
    }

    fn story_update(peer: base::Peer, item: Option<types::StoryItem>) -> base::Update {
        let story = item.map_or(base::StoryItem::StoryItemDeleted(types::StoryItemDeleted { id: 7 }), |item| {
            base::StoryItem::StoryItem(Box::new(item))
        });
        base::Update::UpdateStory(Box::new(types::UpdateStory { peer, story }))
    }

    fn story_item() -> types::StoryItem {
        types::StoryItem {
            pinned: false,
            public: true,
            close_friends: false,
            min: false,
            noforwards: false,
            edited: false,
            contacts: false,
            selected_contacts: false,
            out: false,
            id: 7,
            date: 100,
            from_id: None,
            fwd_from: None,
            expire_date: 200,
            caption: None,
            entities: None,
            media: base::MessageMedia::MessageMediaEmpty,
            media_areas: None,
            privacy: None,
            views: None,
            sent_reaction: None,
            albums: None,
            music: None,
        }
    }

    fn broadcast(id: i64) -> Entities {
        let mut buf = Vec::new();
        for word in [1u32 << 5, 0] {
            word.serialize(&mut buf);
        }
        id.serialize(&mut buf);
        "c".to_owned().serialize(&mut buf);
        base::ChatPhoto::ChatPhotoEmpty.serialize(&mut buf);
        0i32.serialize(&mut buf);
        let channel = Box::new(types::Channel::deserialize_bare(&mut &buf[..]).unwrap());
        Entities { users: Default::default(), chats: [(get_channel_id(id), base::Chat::Channel(channel))].into() }
    }

    #[tokio::test]
    async fn stories_reach_story_handlers() {
        let log = Log::default();
        let mut router = Router::default();
        router.story.push(1, filters::all(), record(&log, "story"));
        dispatch(&router, story_update(get_peer(8), Some(story_item())));
        dispatch(&router, story_update(get_peer(8), None));
        settle().await;
        assert_eq!(*log.lock().unwrap(), ["story"]);
        assert!(router.remove(UpdateKind::Story, 1));
    }

    #[tokio::test]
    async fn story_filters_see_the_chat() {
        let log = Log::default();
        let mut router = Router::default();
        router.story.push(1, filters::channel(), record(&log, "channel"));
        let (client, entities) = (Client::offline(), Arc::new(broadcast(9)));
        for peer in [get_peer(get_channel_id(9)), get_peer(8)] {
            router.dispatch(&client, story_update(peer, Some(story_item())), &entities, &mut Tasks::default());
        }
        settle().await;
        assert_eq!(*log.lock().unwrap(), ["channel"]);
    }

    #[tokio::test]
    async fn business_messages_carry_the_business_bit() {
        let log = Log::default();
        let mut router = Router::default();
        router.business_message.push(1, filters::business(), record(&log, "business"));
        let parsed = filters::create(|_: &Message| true) & filters::business();
        router.business_message.push(2, parsed, record(&log, "parsed"));
        router.business_message.configure(2, Some(1), false);
        router.message.push(3, filters::business(), record(&log, "plain"));
        let message = base::Message::Message(Box::new(Message::bare(1, get_peer(1), 0)));
        let update = types::UpdateBotNewBusinessMessage {
            connection_id: "conn".into(),
            message,
            reply_to_message: None,
            qts: 0,
        };
        dispatch(&router, base::Update::UpdateBotNewBusinessMessage(Box::new(update)));
        dispatch(&router, new_message(2, false));
        settle().await;
        let mut seen = log.lock().unwrap().clone();
        seen.sort_unstable();
        assert_eq!(seen, ["business", "parsed"]);
    }

    #[tokio::test]
    async fn user_reaction_updates_reach_on_reactions() {
        let (client, seen) = (Client::offline(), Arc::new(Mutex::new(Vec::new())));
        let chat = get_channel_id(42);
        let sink = seen.clone();
        client.on_reactions(filters::chat(chat), move |r| {
            let counts: Vec<_> = r.reactions.reactions.iter().map(|c| c.total_count).collect();
            sink.lock().unwrap().push((r.chat.id, r.message_id, r.message_thread_id, counts));
            async { Ok(()) }
        });
        let update = |peer| {
            let reaction = base::Reaction::ReactionEmoji(Box::new(types::ReactionEmoji { emoticon: "👍".into() }));
            let count = types::ReactionCount { chosen_order: None, reaction, count: 2 };
            let reactions = types::MessageReactions {
                min: false,
                can_see_list: false,
                reactions_as_tags: false,
                results: vec![base::ReactionCount::ReactionCount(Box::new(count))],
                recent_reactions: None,
                top_reactors: None,
            };
            base::Update::UpdateMessageReactions(Box::new(types::UpdateMessageReactions {
                peer,
                msg_id: 10,
                top_msg_id: Some(3),
                saved_peer_id: None,
                reactions: base::MessageReactions::MessageReactions(Box::new(reactions)),
            }))
        };
        let router = router_of(&client);
        dispatch(&router, update(get_peer(8)));
        dispatch(&router, update(get_peer(chat)));
        settle().await;
        assert_eq!(*seen.lock().unwrap(), [(chat, 10, Some(3), vec![2])]);
    }

    #[tokio::test]
    async fn pins_in_any_chat_reach_on_pinned_messages() {
        let (client, seen) = (Client::offline(), Arc::new(Mutex::new(Vec::new())));
        let sink = seen.clone();
        client.on_pinned_messages(filters::all(), move |p| {
            sink.lock().unwrap().push((p.chat.id, p.message_ids, p.is_pinned));
            async { Ok(()) }
        });
        let router = router_of(&client);
        let pinned =
            types::UpdatePinnedMessages { pinned: true, peer: get_peer(7), messages: vec![1], pts: 1, pts_count: 1 };
        dispatch(&router, base::Update::UpdatePinnedMessages(Box::new(pinned)));
        let unpinned = types::UpdatePinnedChannelMessages {
            pinned: false,
            channel_id: 42,
            messages: vec![2, 3],
            pts: 1,
            pts_count: 2,
        };
        dispatch(&router, base::Update::UpdatePinnedChannelMessages(Box::new(unpinned)));
        settle().await;
        let mut seen = seen.lock().unwrap().clone();
        seen.sort_unstable();
        assert_eq!(seen, [(get_channel_id(42), vec![2, 3], false), (7, vec![1], true)]);
    }

    #[tokio::test]
    async fn read_receipts_of_every_kind_reach_on_read_history() {
        let (client, seen) = (Client::offline(), Arc::new(Mutex::new(Vec::new())));
        let sink = seen.clone();
        client.on_read_history(filters::all(), move |r| {
            sink.lock().unwrap().push((r.chat.id, r.max_id, r.is_outgoing, r.message_thread_id, r.unread_count));
            async { Ok(()) }
        });
        let router = router_of(&client);
        let inbox = types::UpdateReadHistoryInbox {
            folder_id: None,
            peer: get_peer(7),
            top_msg_id: None,
            max_id: 5,
            still_unread_count: 2,
            pts: 1,
            pts_count: 1,
        };
        dispatch(&router, base::Update::UpdateReadHistoryInbox(Box::new(inbox)));
        let outbox = types::UpdateReadHistoryOutbox { peer: get_peer(8), max_id: 6, pts: 2, pts_count: 1 };
        dispatch(&router, base::Update::UpdateReadHistoryOutbox(Box::new(outbox)));
        let channel =
            types::UpdateReadChannelInbox { folder_id: None, channel_id: 42, max_id: 7, still_unread_count: 0, pts: 3 };
        dispatch(&router, base::Update::UpdateReadChannelInbox(Box::new(channel)));
        let channel = types::UpdateReadChannelOutbox { channel_id: 42, max_id: 8 };
        dispatch(&router, base::Update::UpdateReadChannelOutbox(Box::new(channel)));
        let thread = types::UpdateReadChannelDiscussionInbox {
            channel_id: 43,
            top_msg_id: 3,
            read_max_id: 9,
            broadcast_id: None,
            broadcast_post: None,
        };
        dispatch(&router, base::Update::UpdateReadChannelDiscussionInbox(Box::new(thread)));
        let thread = types::UpdateReadChannelDiscussionOutbox { channel_id: 43, top_msg_id: 3, read_max_id: 10 };
        dispatch(&router, base::Update::UpdateReadChannelDiscussionOutbox(Box::new(thread)));
        settle().await;
        let mut seen = seen.lock().unwrap().clone();
        seen.sort_unstable_by_key(|r| r.1);
        let (a, b) = (get_channel_id(42), get_channel_id(43));
        assert_eq!(
            seen,
            [
                (7, 5, false, None, Some(2)),
                (8, 6, true, None, None),
                (a, 7, false, None, Some(0)),
                (a, 8, true, None, None),
                (b, 9, false, Some(3), None),
                (b, 10, true, Some(3), None),
            ]
        );
    }

    #[tokio::test]
    async fn join_request_counts_reach_on_pending_join_requests() {
        let (client, seen) = (Client::offline(), Arc::new(Mutex::new(Vec::new())));
        let chat = get_channel_id(42);
        let sink = seen.clone();
        client.on_pending_join_requests(filters::chat(chat), move |r| {
            let requesters: Vec<_> = r.recent_requesters.iter().map(|u| u.id).collect();
            sink.lock().unwrap().push((r.chat.id, r.pending_count, requesters));
            async { Ok(()) }
        });
        let router = router_of(&client);
        for peer in [get_peer(-5), get_peer(chat)] {
            let update = types::UpdatePendingJoinRequests { peer, requests_pending: 2, recent_requesters: vec![7, 8] };
            dispatch(&router, base::Update::UpdatePendingJoinRequests(Box::new(update)));
        }
        settle().await;
        assert_eq!(*seen.lock().unwrap(), [(chat, 2, vec![7, 8])]);
    }

    #[tokio::test]
    async fn typing_goes_to_on_chat_action_and_stopped_drafts_to_their_own_kind() {
        let (client, log) = (Client::offline(), Log::default());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        client.on_chat_action(filters::user(7), move |a| {
            let sender = a.from_user.map(|u| u.id);
            sink.lock().unwrap().push((a.chat.id, sender, a.action, a.progress, a.message_thread_id));
            async { Ok(()) }
        });
        let stopped = log.clone();
        client.on_message_generation_stopped(filters::all(), move |_| {
            stopped.lock().unwrap().push("stopped");
            async { Ok(()) }
        });
        let router = router_of(&client);
        let user = |action| {
            base::Update::UpdateUserTyping(Box::new(types::UpdateUserTyping { user_id: 7, top_msg_id: None, action }))
        };
        dispatch(&router, user(base::SendMessageAction::SendMessageTypingAction));
        let stop = types::SendMessageStopDraftAction { random_id: 1 };
        dispatch(&router, user(base::SendMessageAction::SendMessageStopDraftAction(stop)));
        let upload = types::SendMessageUploadPhotoAction { progress: 40 };
        let channel = types::UpdateChannelUserTyping {
            channel_id: 42,
            top_msg_id: Some(3),
            from_id: get_peer(7),
            action: base::SendMessageAction::SendMessageUploadPhotoAction(upload),
        };
        dispatch(&router, base::Update::UpdateChannelUserTyping(Box::new(channel)));
        let group = types::UpdateChatUserTyping {
            chat_id: 5,
            from_id: get_peer(8),
            action: base::SendMessageAction::SendMessageTypingAction,
        };
        dispatch(&router, base::Update::UpdateChatUserTyping(Box::new(group)));
        settle().await;
        let mut seen = seen.lock().unwrap().clone();
        seen.sort_unstable_by_key(|a| a.0);
        let channel = get_channel_id(42);
        assert_eq!(
            seen,
            [
                (channel, Some(7), crate::enums::ChatAction::UploadPhoto, Some(40), Some(3)),
                (7, Some(7), crate::enums::ChatAction::Typing, None, None),
            ]
        );
        assert_eq!(*log.lock().unwrap(), ["stopped"]);
    }

    #[tokio::test]
    async fn balance_changes_reach_on_stars_balance() {
        let (client, seen) = (Client::offline(), Arc::new(Mutex::new(Vec::new())));
        let sink = seen.clone();
        client.on_stars_balance(filters::all(), move |b| {
            sink.lock().unwrap().push(b.balance);
            async { Ok(()) }
        });
        let balance = base::StarsAmount::StarsAmount(Box::new(types::StarsAmount { amount: 5, nanos: 0 }));
        let update = base::Update::UpdateStarsBalance(Box::new(types::UpdateStarsBalance { balance }));
        dispatch(&router_of(&client), update);
        settle().await;
        assert_eq!(*seen.lock().unwrap(), [crate::types::StarAmount::new(5)]);
    }

    #[tokio::test]
    async fn transcription_login_notice_and_draft_updates_reach_their_handlers() {
        let (client, log) = (Client::offline(), Arc::new(Mutex::new(Vec::new())));
        let (transcriptions, logins, notices, drafts) = (log.clone(), log.clone(), log.clone(), log.clone());
        client.on_transcription(filters::chat(7), move |t| {
            let line = format!("transcription {} {} {} {}", t.message_id, t.transcription_id, t.text, t.is_pending);
            transcriptions.lock().unwrap().push(line);
            async { Ok(()) }
        });
        client.on_new_login(filters::all(), move |l| {
            logins.lock().unwrap().push(format!("login {} {:?} {}", l.session_id, l.device, l.is_unconfirmed));
            async { Ok(()) }
        });
        client.on_service_notification(filters::all(), move |n| {
            notices.lock().unwrap().push(format!("notice {} {} {}", n.kind, n.text, n.is_popup));
            async { Ok(()) }
        });
        client.on_draft(filters::chat(7), move |d| {
            drafts.lock().unwrap().push(format!("draft {} {}", d.chat.id, d.draft.is_none()));
            async { Ok(()) }
        });
        let router = router_of(&client);
        for peer in [8, 7] {
            let update = types::UpdateTranscribedAudio {
                pending: false,
                peer: get_peer(peer),
                msg_id: 3,
                transcription_id: 77,
                text: "hello".into(),
                timestamps: None,
            };
            dispatch(&router, base::Update::UpdateTranscribedAudio(Box::new(update)));
            let draft = types::DraftMessageEmpty { date: Some(5), ai_style: None };
            let draft = base::DraftMessage::DraftMessageEmpty(Box::new(draft));
            let update =
                types::UpdateDraftMessage { peer: get_peer(peer), top_msg_id: None, saved_peer_id: None, draft };
            dispatch(&router, base::Update::UpdateDraftMessage(Box::new(update)));
        }
        let login = types::UpdateNewAuthorization {
            unconfirmed: true,
            hash: 9,
            date: Some(1),
            device: Some("phone".into()),
            location: Some("Amsterdam, Netherlands".into()),
        };
        dispatch(&router, base::Update::UpdateNewAuthorization(Box::new(login)));
        let notice = types::UpdateServiceNotification {
            popup: true,
            invert_media: false,
            inbox_date: None,
            r#type: "AUTH_KEY_DROP".into(),
            message: "hi".into(),
            media: base::MessageMedia::MessageMediaEmpty,
            entities: Vec::new(),
        };
        dispatch(&router, base::Update::UpdateServiceNotification(Box::new(notice)));
        settle().await;
        let mut seen = log.lock().unwrap().clone();
        seen.sort_unstable();
        let login = "login 9 Some(\"phone\") true";
        assert_eq!(seen, ["draft 7 true", login, "notice AUTH_KEY_DROP hi true", "transcription 3 77 hello false"]);
    }

    #[tokio::test]
    async fn unhandled_updates_are_the_ones_no_handler_took() {
        let (log, seen) = (Log::default(), Arc::new(Mutex::new(Vec::new())));
        let mut router = Router::default();
        router.message.push(1, filters::command("start") & filters::outgoing(), record(&log, "outgoing /start"));
        router.inline_query.push(2, filters::user(9), record(&log, "inline"));
        router.raw.push((3, record_raw(&log)));
        let sink = seen.clone();
        let unhandled = callback(move |update: Update| {
            let other = match &update {
                Update::Other(other) => Some(other.update().constructor_id()),
                _ => None,
            };
            sink.lock().unwrap().push((update.kind(), other));
            async { Ok(()) }
        });
        router.unhandled.push(4, filters::all(), unhandled);
        // Taken by a handler, then three that no handler's filter matched or no handler exists for.
        dispatch(&router, new_message(1, true));
        dispatch(&router, new_message(2, false));
        dispatch(&router, inline_query());
        dispatch(&router, base::Update::UpdateConfig);
        settle().await;
        let mut log = log.lock().unwrap().clone();
        log.sort_unstable();
        assert_eq!(log, ["outgoing /start", "raw", "raw", "raw", "raw"]);
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 3, "{seen:?}");
        assert!(seen.contains(&(Some(UpdateKind::Message), None)), "{seen:?}");
        assert!(seen.contains(&(Some(UpdateKind::InlineQuery), None)), "{seen:?}");
        assert!(seen.contains(&(None, Some(0xa229_dd06))), "{seen:?}");
    }

    #[tokio::test]
    async fn dispatch_hands_transcriptions_to_waiting_calls() {
        use crate::types::messages_and_media::transcription::Waiter;
        let client = Client::offline();
        let audio = crate::types::TranscribedAudio {
            transcription_id: 77,
            text: String::new(),
            is_pending: true,
            trial_remains_num: None,
            trial_remains_until_date: None,
        };
        let mut transcription = crate::types::Transcription::new(audio, Waiter::new(&client, 9));
        let update = types::UpdateTranscribedAudio {
            pending: false,
            peer: get_peer(7),
            msg_id: 9,
            transcription_id: 77,
            text: "done".into(),
            timestamps: None,
        };
        let update = base::Update::UpdateTranscribedAudio(Box::new(update));
        router_of(&client).dispatch(&client, update, &Arc::default(), &mut Tasks::default());
        assert_eq!(transcription.wait(std::time::Duration::from_secs(5)).await.unwrap(), "done");
    }

    #[test]
    fn included_routers_are_tested_on_facts_unless_an_outer_middleware_needs_the_update() {
        let included = |outer: bool| {
            let mut child = crate::handlers::Router::new();
            child.on_message(filters::command("other"), |_| async { Ok(()) });
            if outer {
                child.outer_middleware(|ctx, next| next.run(ctx));
            }
            let mut root = Router::default();
            root.mount(next_id(), child.0);
            root
        };
        let mut raw = Message::bare(1, get_peer(1), 0);
        raw.message = "/start".into();
        let raw = base::Message::Message(Box::new(raw));
        let me = Me::default();
        let facts = Facts::message(&raw, PeerKinds::message(&raw, &Entities::default()), &me);
        // Nothing in the router can match "/start": the message is never parsed for it.
        assert!(included(false).message.scan(&facts).is_none());
        // Its outer middleware must see every message, so it is parsed.
        assert!(included(true).message.scan(&facts).is_some());
    }
}
