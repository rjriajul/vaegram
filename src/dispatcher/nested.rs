//! The part of routing that runs in an update's task: included routers, their middleware, and the handlers that
//! take values from the update's context. The walk before the task stops at the first of these an update reaches;
//! the rest of that kind's routes, later groups included, are walked here, on the routes as they were then.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use super::router::{List, Mount, Step};
use super::tasks::guard;
use crate::Client;
use crate::errors::Result;
use crate::filters::Pred;
use crate::handlers::{
    BoxFuture, Callback, Data, Endpoint, Event, Item, Mw, Terminal, UpdateContext, UpdateKind, chain,
};
use crate::session::Events;

/// What a router, or the rest of a list, did with an update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Flow {
    /// Nothing matched, or an outer middleware let the update through and nothing inside matched: the routes after
    /// it in the same group get it.
    Unhandled,
    /// A handler ran, or an outer middleware kept the update: the group is taken.
    Handled,
    /// An error a router's `on_error` took: like an `Err`, it ends the update's walk.
    Stop,
}

pub(crate) type Walk = Pin<Box<dyn Future<Output = Result<Flow>> + Send>>;

/// A router's middleware and provided values; the client's router keeps only values. A middleware without a kind
/// runs for every kind the router is included for.
#[derive(Default, Clone)]
pub(crate) struct Layer {
    pub(crate) outer: Vec<(Option<UpdateKind>, Mw)>,
    pub(crate) inner: Vec<(Option<UpdateKind>, Mw)>,
    pub(crate) data: Data,
}

impl Layer {
    /// Whether an outer middleware runs for `kind`.
    pub(crate) fn outer(&self, kind: UpdateKind) -> bool {
        self.outer.iter().any(|(scope, _)| applies(*scope, kind))
    }

    /// Whether an outer middleware was added for `kind` alone, which makes the router take part in that kind even
    /// without a route for it.
    pub(crate) fn scoped_outer(&self, kind: UpdateKind) -> bool {
        self.outer.iter().any(|(scope, _)| *scope == Some(kind))
    }
}

fn applies(scope: Option<UpdateKind>, kind: UpdateKind) -> bool {
    scope.is_none_or(|scope| scope == kind)
}

fn for_kind(list: &[(Option<UpdateKind>, Mw)], kind: UpdateKind) -> impl Iterator<Item = Mw> + '_ {
    list.iter().filter(move |(scope, _)| applies(*scope, kind)).map(|(_, mw)| mw.clone())
}

/// Where a walk stands: the values provided so far, and the inner middleware of the routers it is inside, outermost
/// first.
#[derive(Clone)]
struct Scope {
    client: Client,
    kind: UpdateKind,
    data: Data,
    inner: Vec<Mw>,
    events: Arc<Events>,
}

impl Scope {
    /// Where the walk of an update starts; `data` is what the plugins' gates provided.
    fn start(client: Client, kind: UpdateKind, data: &Data) -> Scope {
        // The client's values, as they are now: `provide` doesn't wait for a new router to be taken.
        let mut provided = client.0.handlers.current().layer.data.clone();
        provided.extend(data);
        let events = client.0.events.clone();
        Scope { client, kind, data: provided, inner: Vec::new(), events }
    }

    /// The scope inside a router with `layer`.
    fn inside(&self, layer: &Layer) -> Scope {
        let mut scope = self.clone();
        scope.data.extend(&layer.data);
        scope.inner.extend(for_kind(&layer.inner, self.kind));
        scope
    }

    /// Tests `filter` on the parsed update; a panic in it counts as no match, as before the task.
    fn test(&self, filter: &Pred, item: &dyn Event) -> bool {
        let me = self.client.0.me.lock().unwrap().clone();
        let facts = item.view(&me);
        let test = || filter.eval(&facts, item.as_any());
        guard(&self.events, self.kind, item.about().chat_id, test).unwrap_or(false)
    }

    fn context(&self, item: Item) -> UpdateContext {
        let mut ctx = UpdateContext::of(self.client.clone(), self.kind, item, self.data.clone());
        ctx.set_inner(self.inner.clone());
        ctx
    }

    /// Runs a matched handler inside the inner middleware.
    fn run(&self, item: Item, terminal: Terminal) -> BoxFuture {
        chain(&self.inner, self.context(item), terminal)
    }
}

/// The routes chosen for an update before its task: the plain handlers that matched, then the route the walk goes on
/// from, with the group a handler already took.
pub(crate) struct Chosen {
    pub(crate) matched: Vec<usize>,
    pub(crate) rest: Option<(usize, Option<i32>)>,
}

/// What `List::choose` left for the update's task.
pub(crate) enum Plan {
    /// Everything, choosing the routes included: the plugins' middleware goes around it, after these checks of their
    /// gates.
    Whole(Vec<Mw>),
    Chosen(Chosen),
}

/// Carries out `plan` in the update's task. `data` is what the plugins' gates provided.
pub(crate) fn resume(list: List, kind: UpdateKind, plan: Plan, data: Data, item: Item) -> Walk {
    let scope = Scope::start(item.origin().clone(), kind, &data);
    match plan {
        Plan::Whole(mut outer) => {
            outer.extend(list.outer().iter().map(|(_, mw)| mw.clone()));
            around(outer, item, scope, |item, scope| whole(list, item, scope))
        }
        Plan::Chosen(chosen) => run_chosen(list, chosen, item, scope),
    }
}

/// Runs the chosen routes, inside the plugins' middleware that goes around handlers alone.
fn run_chosen(list: List, chosen: Chosen, item: Item, scope: Scope) -> Walk {
    if list.wraps().is_empty() {
        return in_order(list, chosen, item, scope);
    }
    let wraps = list.wraps().to_vec();
    around(wraps, item, scope, |item, scope| in_order(list, chosen, item, scope))
}

/// The matched handlers, then the rest of the walk.
fn in_order(list: List, chosen: Chosen, item: Item, scope: Scope) -> Walk {
    Box::pin(async move {
        let Chosen { matched, rest } = chosen;
        let mut flow = Flow::Unhandled;
        let mut item = Some(item);
        for (n, &at) in matched.iter().enumerate() {
            let last = n + 1 == matched.len() && rest.is_none();
            if let (Step::Call(callback), Some(item)) = (&list.routes[at].step, hand(&mut item, last)) {
                callback(item).await?;
                flow = Flow::Handled;
            }
        }
        let (Some((at, group)), Some(item)) = (rest, item) else { return Ok(flow) };
        Ok(match walk(list, at, group, item, scope).await? {
            Flow::Unhandled => flow,
            rest => rest,
        })
    })
}

/// The update for the next handler: the last one gets it itself, the ones before it a clone.
pub(super) fn hand(item: &mut Option<Item>, last: bool) -> Option<Item> {
    if last { item.take() } else { item.as_ref().map(|item| item.copy()) }
}

/// The same walk as before the task: groups in order, the first match of each, `stop` ending it; an `Err` ends it
/// too and goes up.
fn walk(list: List, start: usize, mut group: Option<i32>, item: Item, scope: Scope) -> Walk {
    Box::pin(async move {
        let mut flow = Flow::Unhandled;
        let mut item = Some(item);
        for (at, route) in list.routes.iter().enumerate().skip(start) {
            if group == Some(route.group) {
                continue;
            }
            // Past the last route the update was handed to for good, there is none.
            let Some(held) = &item else { break };
            let last = at + 1 == list.routes.len();
            let did = match &route.step {
                Step::Router(mount) => match hand(&mut item, last) {
                    Some(item) => enter(mount, item, &scope).await?,
                    None => break,
                },
                Step::Call(_) | Step::Handle(_) if !scope.test(&route.filter, &**held) => continue,
                step => {
                    let Some(item) = hand(&mut item, last || route.stop) else { break };
                    match step {
                        Step::Call(callback) if scope.inner.is_empty() => callback(item).await?,
                        Step::Call(callback) => scope.run(item, plain(callback.clone())).await?,
                        Step::Handle(endpoint) => scope.run(item, taking(endpoint.clone())).await?,
                        Step::Router(_) => {}
                    }
                    Flow::Handled
                }
            };
            match did {
                Flow::Unhandled => continue,
                Flow::Stop => return Ok(Flow::Stop),
                Flow::Handled => flow = Flow::Handled,
            }
            if route.stop {
                break;
            }
            group = Some(route.group);
        }
        Ok(flow)
    })
}

/// Hands the update to an included router: its filter, then its outer middleware around its routes. An `Err` from
/// inside goes to the router's `on_error` when it has one, and ends the walk; otherwise it goes up.
fn enter(mount: &Mount, item: Item, parent: &Scope) -> Walk {
    let (node, list) = (&mount.node, mount.list().clone());
    if list.filter.as_ref().is_some_and(|filter| !parent.test(filter, &*item)) {
        return Box::pin(std::future::ready(Ok(Flow::Unhandled)));
    }
    let kind = parent.kind;
    let scope = parent.inside(&node.layer);
    let outer: Vec<Mw> = for_kind(&node.layer.outer, kind).collect();
    let about = item.about();
    let flow = if outer.is_empty() {
        walk(list, 0, None, item, scope)
    } else {
        around(outer, item, scope, |item, scope| walk(list, 0, None, item, scope))
    };
    let Some(on_error) = node.on_error.clone() else { return flow };
    Box::pin(async move {
        match flow.await {
            Err(error) => {
                on_error(about.failed(kind, error)).await;
                Ok(Flow::Stop)
            }
            flow => flow,
        }
    })
}

// What the routes inside an outer middleware did, for the router to report once the middleware returns.
const KEPT: u8 = 0;
const PASSED: u8 = 1;
const HANDLED: u8 = 2;
const STOPPED: u8 = 3;

/// The client's whole list inside the plugins' middleware: what `List::scan`, `List::choose` and the update's task
/// do without one, in the same order. The plain handlers before the first route that needs the walk are all
/// chosen before any of them runs. The fetch options are served after that, so an update that the middleware kept, or
/// that no handler wants, costs no request.
fn whole(list: List, item: Item, scope: Scope) -> Walk {
    Box::pin(async move {
        let mut matched = Vec::new();
        let rest = {
            let me = scope.client.0.me.lock().unwrap().clone();
            let rest = list.match_facts(&item.view(&me), &mut matched);
            rest.and_then(|start| list.match_item(start, &mut matched, |filter| scope.test(filter, &*item)))
        };
        if matched.is_empty() && rest.is_none() {
            return Ok(Flow::Unhandled);
        }
        let item = if item.wants_fetch() { item.fetch().await } else { item };
        let rest = rest.map(|at| (at, matched.last().map(|&at| list.routes[at].group)));
        run_chosen(list, Chosen { matched, rest }, item, scope).await
    })
}

/// Runs outer middleware around `inside`, which walks the routes. A middleware that returns without running `next`
/// keeps the update; one that runs it when nothing inside matched lets it through.
fn around(outer: Vec<Mw>, item: Item, scope: Scope, inside: impl FnOnce(Item, Scope) -> Walk + Send + 'static) -> Walk {
    let context = scope.context(item);
    let inside = Box::new(move |mut ctx: UpdateContext| {
        let item = ctx.take_item();
        // What the middleware provided reaches the routes inside.
        inside(item, Scope { data: ctx.into_data(), ..scope })
    });
    Box::pin(through(outer, context, inside))
}

/// [`around`] once the update is in its context.
async fn through(
    outer: Vec<Mw>,
    context: UpdateContext,
    inside: Box<dyn FnOnce(UpdateContext) -> Walk + Send>,
) -> Result<Flow> {
    let state = Arc::new(AtomicU8::new(KEPT));
    let seen = state.clone();
    let terminal: Terminal = Box::new(move |ctx: UpdateContext| -> BoxFuture {
        // Until the walk ends: a middleware that drops `next` halfway may have cut a handler short.
        seen.store(HANDLED, Ordering::Relaxed);
        Box::pin(async move {
            let flow = inside(ctx).await;
            let state = match &flow {
                Ok(Flow::Unhandled) => PASSED,
                Ok(Flow::Stop) => STOPPED,
                // A middleware that catches an `Err` from inside has dealt with the update.
                Ok(Flow::Handled) | Err(_) => HANDLED,
            };
            seen.store(state, Ordering::Relaxed);
            flow.map(drop)
        })
    });
    chain(&outer, context, terminal).await?;
    Ok(match state.load(Ordering::Relaxed) {
        PASSED => Flow::Unhandled,
        STOPPED => Flow::Stop,
        _ => Flow::Handled,
    })
}

/// The end of a middleware chain for a `Router::on_*` handler.
fn plain(callback: Callback<Item>) -> Terminal {
    Box::new(move |mut ctx: UpdateContext| -> BoxFuture { callback(ctx.take_item()) })
}

/// The end of a middleware chain for a handler that takes values from the context: it takes them, then the update.
fn taking(endpoint: Endpoint) -> Terminal {
    Box::new(move |ctx: UpdateContext| -> BoxFuture { endpoint(ctx) })
}
