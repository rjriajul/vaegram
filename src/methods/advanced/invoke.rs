use std::any::Any;
use std::ops::ControlFlow;
use std::pin::Pin;
use std::time::Duration;

use crate::Client;
use crate::client::{Borrowed, quiet};
use crate::dispatcher::cache::BusinessHome;
use crate::errors::{Error, Result, RpcError};
use crate::raw::core::request_bytes;
use crate::raw::{Deserializable, RemoteCall, Serializable, base, functions};
use crate::session::no_updates::needs_updates;
use crate::session::pacer::Pace;
use crate::session::transfer::invoke_paced_part;
use crate::session::{RateCategory, RateLimiter, Session, Tally, init_connection};

const MAX_MIGRATIONS: usize = 3;

/// Who a call goes to, for the rate limiter: the chat whose own limits it waits on, if any, and whether it pays to go
/// over the broadcast limit (`allow_paid_floodskip`), which takes it past the global bucket.
#[derive(Clone, Copy, Default)]
struct Route {
    chat: Option<i64>,
    paid_broadcast: bool,
}

/// A request on its way out, as bytes. Everything that sends one takes this and not the request's own type, so it is
/// compiled once and not again for each of the hundreds of requests. The price is one copy of the body for each try;
/// file parts, the only big ones, go out another way.
pub(crate) struct Outgoing<'a> {
    /// The request the retry policy and the rate limiter count it as; the connection reports it under this name too
    /// when no wrapper goes around it.
    name: &'static str,
    body: Vec<u8>,
    /// How long one try waits; `None` is the client's `request_timeout`.
    timeout: Option<Duration>,
    route: Route,
    /// The data center that serves it, when that isn't always the home one.
    dc: Option<i32>,
    /// The business connection it goes through.
    business: Option<&'a str>,
    /// Whether a migrate answer moved the business connection already.
    moved: bool,
    /// Whether it went out again under a new key already, as its data center had lost the old one.
    pub(crate) rekeyed: bool,
    /// Whether the rate limiter let it go already: it asks once a call, not once a try.
    admitted: bool,
    tally: Tally,
}

impl Outgoing<'_> {
    fn new<R: RemoteCall>(request: &R) -> Result<Self> {
        Ok(Outgoing {
            name: R::NAME,
            body: request_bytes(request)?,
            timeout: None,
            route: Route::default(),
            dc: None,
            business: None,
            moved: false,
            rekeyed: false,
            admitted: false,
            tally: Tally::default(),
        })
    }

    /// For the call sent once more to another data center or under a new key: the retry policy gets its next failure
    /// as the first.
    pub(crate) fn start_over(&mut self) {
        self.tally = Tally::default();
    }

    pub(crate) fn set_default_timeout(&mut self, timeout: Duration) {
        self.timeout.get_or_insert(timeout);
    }
}

/// The wrappers around a request: the bytes that go in front of it, and the TL name of the outermost.
#[derive(Default)]
pub(crate) struct Wrappers {
    head: Vec<u8>,
    outermost: Option<&'static str>,
}

impl Wrappers {
    /// Adds `wrapper` inside the ones already there. A wrapper's query is its last field, so what it writes around
    /// [`Inside`] is what goes in front of the query.
    fn add<W: RemoteCall>(&mut self, wrapper: W) -> Result<()> {
        self.head.append(&mut request_bytes(&wrapper)?);
        self.outermost.get_or_insert(W::NAME);
        Ok(())
    }
}

/// The query of a wrapper in [`Wrappers`]: it writes nothing.
struct Inside;

impl Serializable for Inside {
    fn serialize(&self, _: &mut Vec<u8>) {}
}

impl RemoteCall for Inside {
    const NAME: &'static str = "";
    type Return = bool;
}

impl Client {
    /// Sends a raw request and returns its decoded answer.
    ///
    /// Uses the client's `request_timeout`. The request waits on the rate limiter and follows the retry policy
    /// described at [`invoke_with_timeout`](Client::invoke_with_timeout). The client doesn't look at the users and
    /// chats in the answer: hand them to `Client::remember_peers` (feature `unstable-raw`) to use them by id
    /// afterwards.
    ///
    /// ```no_run
    /// # async fn f<R: vaegram::raw::RemoteCall>(client: &vaegram::Client, request: &R) -> vaegram::Result<()> {
    /// let _ = client.invoke(request).await?;
    /// # Ok(()) }
    /// ```
    pub async fn invoke<R: RemoteCall>(&self, request: &R) -> Result<R::Return> {
        self.answer(Outgoing::new(request)?).await
    }

    /// Sends a raw request and gives up on it after `timeout`.
    ///
    /// A request that times out is forgotten: the server is asked not to send its answer, and the connection
    /// carries on. After a failure the client's retry policy decides whether the request goes out again, each try
    /// with the full `timeout`: by default FLOOD_WAITs up to a minute are slept off, five times, and the next
    /// one goes to the caller. A message send that fails with a 500 `INTERDC_*` error, trouble between Telegram's own
    /// data centers, goes again up to three times by default, after 1, 2 and 4 seconds; any other request hands that
    /// error over at once. Every try sends the same bytes, so a message keeps its `random_id` and isn't sent twice,
    /// though the call can fail with `RANDOM_ID_DUPLICATE` if an earlier try did go through. In Bot API mode, where a
    /// message has no `random_id`, that error goes to the caller at once too.
    /// [`AutoSleep`](crate::session::AutoSleep) lists the requests. `tokio::time::timeout` around the call bounds the
    /// whole wait.
    ///
    /// ```no_run
    /// # async fn f<R: vaegram::raw::RemoteCall>(client: &vaegram::Client, request: &R) -> vaegram::Result<()> {
    /// let _ = client.invoke_with_timeout(request, std::time::Duration::from_secs(5)).await?;
    /// # Ok(()) }
    /// ```
    pub async fn invoke_with_timeout<R: RemoteCall>(&self, request: &R, timeout: Duration) -> Result<R::Return> {
        self.answer(Outgoing { timeout: Some(timeout), ..Outgoing::new(request)? }).await
    }

    /// [`invoke`](Client::invoke) for a request that goes to one chat, `chat_id` (users positive, groups and
    /// channels negative): it also waits on that chat's own limits when the rate limiter has them
    /// ([`RateLimits::per_chat`](crate::session::RateLimits::per_chat)), and a FLOOD_WAIT or SLOWMODE_WAIT answer
    /// holds that chat's next call back by the wait, and no other chat's. The client's own sends, edits, forwards
    /// and copies go this way.
    ///
    /// ```no_run
    /// # async fn f<R: vaegram::raw::RemoteCall>(client: &vaegram::Client, request: &R) -> vaegram::Result<()> {
    /// let _ = client.invoke_for_chat(-1001234567890, request).await?;
    /// # Ok(()) }
    /// ```
    pub async fn invoke_for_chat<R: RemoteCall>(&self, chat_id: i64, request: &R) -> Result<R::Return> {
        self.invoke_to_chat(chat_id, false, request).await
    }

    /// `invoke_for_chat` for a message that may pay to go over the broadcast limit: with `paid_broadcast`, a bot's
    /// call skips the global bucket, while the chat's limits and its category's still hold. A user can't pay that, so
    /// the flag skips nothing for one.
    pub(crate) async fn invoke_to_chat<R: RemoteCall>(
        &self,
        chat_id: i64,
        paid_broadcast: bool,
        request: &R,
    ) -> Result<R::Return> {
        let route = Route { chat: Some(chat_id), paid_broadcast };
        self.answer(Outgoing { route, ..Outgoing::new(request)? }).await
    }

    /// Sends `call` and reads its answer. Of all the sending, only this and the few lines that call it are compiled
    /// for each type of request or answer.
    async fn answer<T: Deserializable>(&self, mut call: Outgoing<'_>) -> Result<T> {
        loop {
            let answer = self.send_call(&mut call).await?;
            match T::from_bytes(&answer) {
                Ok(answer) => return Ok(answer),
                Err(error) => self.retry_unread(&mut call, error.into()).await?,
            }
        }
    }

    /// What follows an answer that didn't decode: the same as after any other failure.
    fn retry_unread<'a>(
        &'a self,
        call: &'a mut Outgoing<'_>,
        error: Error,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move { sleep_or_fail(&self.session(), call, self.limiter(), error).await })
    }

    /// Whether updates are off for the request called `name`: always with `no_updates`, and for the ones that only
    /// read with `auto_no_updates`.
    fn quiet_for(&self, name: &str) -> bool {
        self.0.options.no_updates || (self.0.auto_no_updates && !needs_updates(name))
    }

    /// Sends `call`, again as long as the retry policy says so, and returns the TL bytes of its answer. A `*_MIGRATE_*`
    /// answer to a call through a business connection moves the connection and sends the call once more there. The
    /// first time, it waits for the rate limiter, before the request's own timeout starts.
    // Boxed: callers' `Send` proofs stop here (nightly `recursion_depth_exceeding_limit`), and as a plain function it
    // isn't compiled again in every crate that sends a request.
    fn send_call<'a>(
        &'a self,
        call: &'a mut Outgoing<'_>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>>> + Send + 'a>> {
        Box::pin(async move {
            if !std::mem::replace(&mut call.admitted, true) {
                self.limit(call.name, call.route).await;
            }
            loop {
                let result = self.send_wrapped(call).await;
                let Some(connection_id) = call.business else { return result };
                match result.as_ref().err().and_then(Error::rpc).and_then(RpcError::migrate_dc) {
                    Some(to) if !call.moved && Some(to) != call.dc => {
                        self.0.caches.move_business(connection_id, to);
                        // The other data center may have lost its key too.
                        (call.dc, call.moved, call.rekeyed) = (Some(to), true, false);
                        call.start_over();
                    }
                    _ => return result,
                }
            }
        })
    }

    /// Sends `call` to its data center inside the wrappers it needs: takeout outside, then the business connection,
    /// then updates off, right around the request. Away from home, `initConnection` goes around them all.
    async fn send_wrapped(&self, call: &mut Outgoing<'_>) -> Result<Vec<u8>> {
        let session = self.session();
        let away = call.dc.filter(|&dc_id| dc_id != session.dc_id()).map(|dc_id| self.dc(dc_id)).transpose()?;
        let mut wrappers = Wrappers::default();
        if away.is_some() {
            // A reopened file connection hasn't sent its layer, and the answer can carry users.
            wrappers.add(init_connection(self.0.api_id, &self.0.options, Inside))?;
        }
        if let Some(takeout_id) = self.1 {
            wrappers.add(functions::InvokeWithTakeout { takeout_id, query: Inside })?;
        }
        if let Some(connection_id) = call.business {
            let connection_id = connection_id.into();
            wrappers.add(functions::InvokeWithBusinessConnection { connection_id, query: Inside })?;
        }
        if self.quiet_for(call.name) {
            wrappers.add(quiet(Inside))?;
        }
        match away {
            Some(dc) => self.send_on_file_connection(dc, call, &wrappers).await,
            None => send_sleeping_floods(&session, call, &wrappers, self.limiter()).await,
        }
    }

    /// Waits for the rate limiter's go-ahead, if there is one.
    async fn limit(&self, name: &'static str, route: Route) {
        let Some(limiter) = &self.0.limiter else { return };
        // Only a bot can pay to go over the broadcast limit.
        let global = !route.paid_broadcast || !self.0.me.lock().unwrap().is_bot;
        limiter.acquire_routed(RateCategory::of(name), route.chat, global).await;
    }

    pub(crate) fn limiter(&self) -> Option<&RateLimiter> {
        self.0.limiter.as_ref()
    }

    /// Sends `request` to data center `dc_id` under this login, which is exported there the first time. The home
    /// DC takes a plain `invoke`. An unknown one fails with `Error::InvalidDc` before anything is sent. Updates in
    /// the answer aren't dispatched. Calls in flight end with `Error::Disconnected` on `stop_transmission` or
    /// `disconnect`, which close the connections they share with file transfers.
    ///
    /// ```no_run
    /// # async fn f<R: vaegram::raw::RemoteCall>(client: &vaegram::Client, request: &R) -> vaegram::Result<()> {
    /// let _ = client.invoke_in_dc(2, request).await?;
    /// # Ok(()) }
    /// ```
    pub async fn invoke_in_dc<R: RemoteCall>(&self, dc_id: i32, request: &R) -> Result<R::Return> {
        self.answer(Outgoing { dc: Some(dc_id), ..Outgoing::new(request)? }).await
    }

    /// A file part on a transfer connection, inside this client's takeout session if it has one; see
    /// `part_timeout` for `timeout`, and `invoke_paced_part` for `pace` and the unread answer.
    pub(crate) async fn invoke_file_part<R: RemoteCall>(
        &self,
        session: &Session,
        request: &R,
        timeout: Duration,
        pace: Pace<'_>,
    ) -> Result<Vec<u8>> {
        match self.1 {
            Some(takeout_id) => {
                let request = functions::InvokeWithTakeout { takeout_id, query: Borrowed(request) };
                invoke_paced_part(session, &request, timeout, pace).await
            }
            None => invoke_paced_part(session, request, timeout, pace).await,
        }
    }

    /// Raw requests sent through the business connection `connection_id`, as the account behind it:
    /// `client.business(id).invoke(&request)`. See [`BusinessInvoker::invoke`].
    ///
    /// Experimental (`unstable-raw`): may change or go away in any release. Available with the `unstable-raw`
    /// feature.
    ///
    /// ```no_run
    /// # async fn f<R: vaegram::raw::RemoteCall>(
    /// #     client: &vaegram::Client,
    /// #     request: &R,
    /// # ) -> vaegram::Result<()>
    /// # where
    /// #     R::Return: 'static,
    /// # {
    /// let _ = client.business("business_connection_id").invoke(request).await?;
    /// # Ok(()) }
    /// ```
    #[cfg(feature = "unstable-raw")]
    pub fn business(&self, connection_id: impl Into<String>) -> BusinessInvoker<'_> {
        BusinessInvoker { client: self, connection_id: connection_id.into() }
    }

    /// Sends `request` through the business connection `connection_id`, or plainly without one, and hands the
    /// request back: a short "sent" update only carries what Telegram changed, the rest comes from it.
    ///
    /// Telegram serves a connection on the data center its `dc_id` names, which needn't be this client's. It's
    /// remembered from `updateBotBusinessConnect` and fetched once when unknown. A `*_MIGRATE_<dc>` answer moves the
    /// connection, not the client, and the request is sent once more there.
    pub(crate) async fn invoke_business<R: RemoteCall>(
        &self,
        connection_id: Option<&str>,
        request: R,
    ) -> Result<(R::Return, R)>
    where
        R::Return: 'static,
    {
        self.invoke_business_routed(Route::default(), connection_id, request).await
    }

    /// `invoke_business` for a request that goes to the chat `chat_id`, as
    /// [`invoke_to_chat`](Self::invoke_to_chat) sends it. The chat's limits are keyed by its id alone, whatever the
    /// connection.
    pub(crate) async fn invoke_business_for_chat<R: RemoteCall>(
        &self,
        chat_id: i64,
        paid_broadcast: bool,
        connection_id: Option<&str>,
        request: R,
    ) -> Result<(R::Return, R)>
    where
        R::Return: 'static,
    {
        self.invoke_business_routed(Route { chat: Some(chat_id), paid_broadcast }, connection_id, request).await
    }

    async fn invoke_business_routed<R: RemoteCall>(
        &self,
        route: Route,
        connection_id: Option<&str>,
        request: R,
    ) -> Result<(R::Return, R)>
    where
        R::Return: 'static,
    {
        let mut call = Outgoing { route, business: connection_id, ..Outgoing::new(&request)? };
        let Some(connection_id) = connection_id else { return Ok((self.answer(call).await?, request)) };
        call.dc = Some(self.business_home(connection_id).await?.dc_id);
        // Counted as the request inside, not as the wrapper. A resend to the DC a migrate answer names is the same
        // call, so it waits on the limiter once.
        let mut answer: R::Return = self.answer(call).await?;
        name_connection(&mut answer, connection_id);
        Ok((answer, request))
    }

    /// The account and data center of the business connection `connection_id`, fetched once if not seen yet.
    // Boxed: callers' `Send` proofs stop here, not in the fetch (nightly `recursion_depth_exceeding_limit`).
    pub(crate) fn business_home<'a>(
        &'a self,
        connection_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<BusinessHome>> + Send + 'a>> {
        Box::pin(async move {
            match self.0.caches.business_home(connection_id) {
                Some(home) => Ok(home),
                None => {
                    let connection = self.get_business_connection(connection_id).await?;
                    Ok(BusinessHome { user_id: connection.user.id, dc_id: connection.dc_id })
                }
            }
        })
    }

    pub(crate) async fn invoke_migrating<R: RemoteCall>(&self, request: &R) -> Result<R::Return> {
        let mut migrations = 0;
        loop {
            let result = self.invoke(request).await;
            match result.as_ref().err().and_then(Error::rpc).and_then(RpcError::migrate_dc) {
                Some(dc_id) if migrations < MAX_MIGRATIONS => {
                    self.switch_dc(dc_id).await?;
                    migrations += 1;
                }
                _ => return result,
            }
        }
    }
}

/// Sends raw requests through one business connection; made by [`Client::business`].
///
/// Experimental (`unstable-raw`): may change or go away in any release.
#[cfg(feature = "unstable-raw")]
#[derive(Debug, Clone)]
pub struct BusinessInvoker<'a> {
    client: &'a Client,
    connection_id: String,
}

#[cfg(feature = "unstable-raw")]
impl BusinessInvoker<'_> {
    /// Sends `request` inside `invokeWithBusinessConnection` and returns its decoded answer.
    ///
    /// It goes to the data center Telegram serves the connection on, which needn't be this client's: that DC is
    /// remembered from `updateBotBusinessConnect` and fetched once when unknown, and a `*_MIGRATE_<dc>` answer moves
    /// the connection, not the client. The rate limiter counts the request as itself, not as the wrapper. Messages
    /// parsed from the answer carry the connection id.
    pub async fn invoke<R: RemoteCall>(&self, request: &R) -> Result<R::Return>
    where
        R::Return: 'static,
    {
        let (answer, _) = self.client.invoke_business(Some(self.connection_id.as_str()), Borrowed(request)).await?;
        Ok(answer)
    }
}

/// Telegram answers a request sent through a business connection with business updates whose connection id is
/// empty; they get the one the request went through, so the messages parsed from them carry it.
fn name_connection(answer: &mut dyn Any, connection_id: &str) {
    let Some(updates) = answer.downcast_mut::<base::Updates>() else { return };
    let updates = match updates {
        base::Updates::Updates(u) => u.updates.as_mut_slice(),
        base::Updates::UpdatesCombined(u) => u.updates.as_mut_slice(),
        base::Updates::UpdateShort(u) => std::slice::from_mut(&mut u.update),
        _ => return,
    };
    for update in updates {
        let named = match update {
            base::Update::UpdateBotNewBusinessMessage(u) => &mut u.connection_id,
            base::Update::UpdateBotEditBusinessMessage(u) => &mut u.connection_id,
            _ => continue,
        };
        if named.is_empty() {
            connection_id.clone_into(named);
        }
    }
}

tokio::task_local! {
    static NO_RETRIES: ();
}

/// Runs `future` with every request it sends going out once, whatever the retry policy says: a failure, a
/// FLOOD_WAIT included, goes straight back to the caller.
pub(crate) async fn without_retries<F: Future>(future: F) -> F::Output {
    NO_RETRIES.scope((), future).await
}

/// Sends `call` on `session`, asking the session's retry policy after every failure whether to send it again.
pub(crate) async fn send_sleeping_floods(
    session: &Session,
    call: &mut Outgoing<'_>,
    wrappers: &Wrappers,
    limiter: Option<&RateLimiter>,
) -> Result<Vec<u8>> {
    let name = wrappers.outermost.unwrap_or(call.name);
    let timeout = call.timeout.unwrap_or(session.options().request_timeout);
    loop {
        let body = [&wrappers.head[..], &call.body].concat();
        match session.send_bytes(name, body, timeout).await {
            Ok(answer) => return Ok(answer),
            Err(error) => sleep_or_fail(session, call, limiter, error).await?,
        }
    }
}

/// Sleeps as long as the retry policy of `session` says before `call` goes out again after `error`, or hands `error`
/// back when it doesn't. When the call goes to one chat, a FLOOD_WAIT or SLOWMODE_WAIT answer that is slept off holds
/// that chat back in `limiter` as long, so the calls queued for it don't meet the same wait. One handed to the caller
/// holds nothing: the caller decides.
async fn sleep_or_fail(
    session: &Session,
    call: &mut Outgoing<'_>,
    limiter: Option<&RateLimiter>,
    error: Error,
) -> Result<()> {
    if NO_RETRIES.try_with(|_| ()).is_ok() {
        return Err(error);
    }
    // The Bot API answered, so the request may be done: sent again, it could post a message twice.
    #[cfg(feature = "bot-api")]
    if crate::bot_api::media::unreadable(&error) {
        return Err(error);
    }
    call.tally.failed(&error);
    let ControlFlow::Continue(wait) = session.should_retry(call.name, &error, call.tally, None, false) else {
        return Err(error);
    };
    if let (Some(limiter), Some(chat_id), true) = (limiter, call.route.chat, is_chat_wait(&error)) {
        limiter.penalize_chat(chat_id, wait);
    }
    call.tally.slept += wait;
    tokio::time::sleep(wait).await;
    Ok(())
}

/// Whether an answer is a FLOOD_WAIT or SLOWMODE_WAIT, a wait asked of the chat a call went to. Other waits, such
/// as FLOOD_PREMIUM_WAIT, aren't about the chat.
fn is_chat_wait(error: &Error) -> bool {
    error.is("FLOOD_WAIT") || error.is("SLOWMODE_WAIT")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::sync::mpsc;
    use tokio::time::Instant;

    use super::*;
    use crate::connection::Options;
    use crate::enums::ChatAction;
    use crate::errors::RpcError;
    use crate::raw::{Serializable, base, types};
    use crate::session::RateCategory::{Account, Admin, Bulk, Global, Media, Message, Query};
    use crate::session::{
        AutoSleep, ChatRateLimits, NoRetries, RateLimiter, RateLimits, Retry, RetryContext, RetryPolicy,
    };

    const FOREIGN_DC: i32 = 4;

    fn flood(seconds: u32) -> Error {
        Error::Rpc(RpcError::parse(420, &format!("FLOOD_WAIT_{seconds}")))
    }

    // Answers FLOOD_WAIT_1 first, then a pong.
    fn flooded(flood_sleep_threshold: Duration) -> (Client, mpsc::UnboundedReceiver<Vec<u8>>) {
        let (mut client, sent) =
            Client::scripted_raw(vec![Err(flood(1)), Ok(types::Pong { msg_id: 0, ping_id: 7 }.to_bytes())]);
        let retry = Retry::new(AutoSleep::new().threshold(flood_sleep_threshold));
        client.set_options(Options::new().retry(retry));
        (client, sent)
    }

    fn count(sent: &mut mpsc::UnboundedReceiver<Vec<u8>>) -> usize {
        std::iter::from_fn(|| sent.try_recv().ok()).count()
    }

    async fn invoke_on_foreign_dc(replies: Vec<Result<Vec<u8>>>) -> Result<bool> {
        let client = Client::offline();
        let (foreign, _sent) = Session::scripted(replies);
        client.0.transfers.insert(client.dc(FOREIGN_DC).unwrap(), &foreign);
        client.invoke_inline(FOREIGN_DC, functions::account::UpdateStatus { offline: false }).await
    }

    #[tokio::test]
    async fn zero_threshold_hands_flood_waits_to_the_caller() {
        let (client, mut sent) = flooded(Duration::ZERO);
        let e = client.invoke(&functions::Ping { ping_id: 7 }).await.unwrap_err();
        let Error::Rpc(e) = e else { panic!("{e}") };
        assert_eq!((e.name.as_str(), e.value, count(&mut sent)), ("FLOOD_WAIT", Some(1), 1));
    }

    #[tokio::test]
    async fn invoke_in_dc_on_the_home_dc_is_a_plain_invoke() {
        let (client, mut sent) = Client::scripted_raw(vec![Ok(types::Pong { msg_id: 0, ping_id: 7 }.to_bytes())]);
        let ping = functions::Ping { ping_id: 7 };
        assert!(client.invoke_in_dc(2, &ping).await.is_ok());
        assert_eq!(sent.try_recv().unwrap(), ping.to_bytes());
    }

    #[tokio::test]
    async fn a_takeout_client_wraps_every_request() {
        let pong = || Ok(types::Pong { msg_id: 0, ping_id: 7 }.to_bytes());
        let (client, mut sent) = Client::scripted_raw(vec![pong(), pong()]);
        let takeout = Client(client.0.clone(), Some(7));
        let ping = functions::Ping { ping_id: 7 };
        let wrapped = functions::InvokeWithTakeout { takeout_id: 7, query: functions::Ping { ping_id: 7 } }.to_bytes();
        assert!(takeout.invoke(&ping).await.is_ok());
        assert_eq!(sent.try_recv().unwrap(), wrapped);
        assert!(takeout.clone().invoke(&ping).await.is_ok());
        assert_eq!(sent.try_recv().unwrap(), wrapped);
    }

    #[tokio::test]
    async fn invoke_in_dc_from_a_takeout_client_wraps_inside_init_connection() {
        let client = Client::offline();
        let (foreign, mut sent) = Session::scripted(vec![Ok(types::Pong { msg_id: 0, ping_id: 7 }.to_bytes())]);
        client.0.transfers.insert(client.dc(FOREIGN_DC).unwrap(), &foreign);
        let takeout = Client(client.0.clone(), Some(7));
        assert!(takeout.invoke_in_dc(FOREIGN_DC, &functions::Ping { ping_id: 7 }).await.is_ok());
        let wrapped = functions::InvokeWithTakeout { takeout_id: 7, query: functions::Ping { ping_id: 7 } };
        let expected = crate::session::init_connection(client.0.api_id, &client.0.options, wrapped).to_bytes();
        assert_eq!(sent.try_recv().unwrap(), expected);
    }

    #[tokio::test]
    async fn invoke_in_dc_imports_the_login_once() {
        use crate::session::test_dc::INVOKE_WITH_LAYER as LAYER;
        use crate::session::test_dc::{EXPORT_AUTHORIZATION, IMPORT_AUTHORIZATION, INIT_CONNECTION, PING, TestDc};
        let dc = TestDc::start([5; 256], false).await;
        let client = dc.client([5; 256]).await;
        for ping_id in 1..=2 {
            let base::Pong::Pong(pong) = client.invoke_in_dc(FOREIGN_DC, &functions::Ping { ping_id }).await.unwrap();
            assert_eq!(pong.ping_id, ping_id);
        }
        let calls = |connection| -> Vec<Vec<u32>> {
            dc.seen().into_iter().filter(|s| s.connection == connection).map(|s| s.ids).collect()
        };
        assert_eq!(calls(1).iter().filter(|ids| **ids == [EXPORT_AUTHORIZATION]).count(), 1);
        let import = vec![LAYER, INIT_CONNECTION, IMPORT_AUTHORIZATION];
        let ping = vec![LAYER, INIT_CONNECTION, PING];
        assert_eq!(calls(2), [import, ping.clone(), ping]);
    }

    #[tokio::test]
    async fn the_observer_sees_the_innermost_tag_of_each_call() {
        use crate::observe::tagged;
        use crate::session::test_dc::TestDc;
        let dc = TestDc::start([5; 256], false).await;
        let (client, tags) = dc.observed_client([5; 256]).await;
        let client = &client;
        let ping = |ping_id| async move { client.invoke(&functions::Ping { ping_id }).await };
        ping(1).await.unwrap();
        tagged(7, ping(2)).await.unwrap();
        tagged(7, async {
            tagged(8, ping(3)).await?;
            ping(4).await
        })
        .await
        .unwrap();
        let pings: Vec<_> = tags.lock().unwrap().iter().filter(|(name, _)| *name == "ping").map(|c| c.1).collect();
        assert_eq!(pings, [None, Some(7), Some(8), Some(7)]);
    }

    #[tokio::test]
    async fn the_login_a_call_moves_to_another_dc_carries_its_tag() {
        use crate::observe::tagged;
        use crate::session::test_dc::TestDc;
        let dc = TestDc::start([5; 256], false).await;
        let (client, tags) = dc.observed_client([5; 256]).await;
        let before = tags.lock().unwrap().len();
        tagged(3, client.invoke_in_dc(FOREIGN_DC, &functions::Ping { ping_id: 1 })).await.unwrap();
        let calls = tags.lock().unwrap()[before..].to_vec();
        // The export on the home DC, then the import and the ping on the new connection.
        assert_eq!(
            calls,
            [("auth.exportAuthorization", Some(3)), ("invokeWithLayer", Some(3)), ("invokeWithLayer", Some(3))]
        );
    }

    #[tokio::test]
    async fn a_no_updates_client_wraps_what_it_sends_to_another_dc() {
        use crate::session::test_dc::INVOKE_WITH_LAYER as LAYER;
        use crate::session::test_dc::{
            EXPORT_AUTHORIZATION, IMPORT_AUTHORIZATION, INIT_CONNECTION, INVOKE_WITHOUT_UPDATES as QUIET, PING, TestDc,
        };
        let dc = TestDc::start([5; 256], false).await;
        let builder = Client::builder("quiet-dc", 1, "hash").session_string(dc.session_string([5; 256]));
        let client = builder.no_updates().connect().await.unwrap();
        client.invoke_in_dc(FOREIGN_DC, &functions::Ping { ping_id: 1 }).await.unwrap();

        // Telegram describes invokeWithoutUpdates as "Invoke a request without subscribing the used connection for
        // updates (this is enabled by default for file queries)" and doesn't say what an unwrapped request does to
        // a connection's subscription, so the export and the import of the login are wrapped like the rest. Behind
        // the layer and initConnection of a fresh connection, every request is.
        let seen: Vec<Vec<u32>> = dc.seen().into_iter().map(|s| s.ids).collect();
        assert!(seen.contains(&vec![QUIET, EXPORT_AUTHORIZATION]), "{seen:?}");
        assert!(seen.contains(&vec![LAYER, INIT_CONNECTION, QUIET, IMPORT_AUTHORIZATION]), "{seen:?}");
        assert!(seen.contains(&vec![LAYER, INIT_CONNECTION, QUIET, PING]), "{seen:?}");
        for ids in &seen {
            let inner: Vec<u32> = ids.iter().copied().filter(|id| ![LAYER, INIT_CONNECTION].contains(id)).collect();
            assert_eq!(inner[0], QUIET, "{ids:?}");
        }
    }

    #[tokio::test]
    async fn invoke_in_dc_on_an_unknown_dc_fails_before_any_request() {
        let (client, mut sent) = Client::recording_raw();
        let result = client.invoke_in_dc(99, &functions::Ping { ping_id: 7 }).await;
        assert!(matches!(result, Err(Error::InvalidDc(99))), "{result:?}");
        assert!(sent.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn short_flood_waits_are_slept_off() {
        let (client, mut sent) = flooded(Duration::from_secs(60));
        let base::Pong::Pong(pong) = client.invoke(&functions::Ping { ping_id: 7 }).await.unwrap();
        assert_eq!((pong.ping_id, count(&mut sent)), (7, 2));
    }

    #[tokio::test(start_paused = true)]
    async fn inline_call_on_another_dc_sleeps_off_a_short_flood_wait() {
        let start = Instant::now();
        let result = invoke_on_foreign_dc(vec![Err(flood(3)), Ok(true.to_bytes())]).await;
        assert!(matches!(result, Ok(true)), "{result:?}");
        assert_eq!(start.elapsed(), Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn inline_call_on_another_dc_returns_a_long_flood_wait() {
        let start = Instant::now();
        let result = invoke_on_foreign_dc(vec![Err(flood(61))]).await;
        assert!(matches!(result, Err(Error::Rpc(e)) if e.code == 420));
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    fn rpc_420(message: &str) -> Result<Vec<u8>> {
        Err(Error::Rpc(RpcError::parse(420, message)))
    }

    async fn ping(replies: Vec<Result<Vec<u8>>>) -> (Result<base::Pong>, usize) {
        ping_with(Options::default(), replies).await
    }

    async fn ping_with(options: Options, mut replies: Vec<Result<Vec<u8>>>) -> (Result<base::Pong>, usize) {
        replies.push(Ok(types::Pong { msg_id: 0, ping_id: 7 }.to_bytes()));
        let (mut client, mut sent) = Client::scripted_raw(replies);
        client.set_options(options);
        let result = client.invoke(&functions::Ping { ping_id: 7 }).await;
        (result, count(&mut sent))
    }

    #[tokio::test(start_paused = true)]
    async fn at_most_five_flood_waits_are_slept_per_call() {
        let (result, sends) = ping((0..6).map(|_| rpc_420("FLOOD_WAIT_1")).collect()).await;
        assert!(matches!(result, Err(Error::Rpc(e)) if e.is("FLOOD_WAIT")));
        assert_eq!(sends, 6);
        let (result, sends) = ping((0..5).map(|_| rpc_420("FLOOD_WAIT_1")).collect()).await;
        assert!(result.is_ok());
        assert_eq!(sends, 6);
    }

    #[tokio::test(start_paused = true)]
    async fn a_setting_of_two_sleeps_two_flood_waits() {
        let two = || Options::new().retry(Retry::new(AutoSleep::new().tries(2)));
        let (result, sends) = ping_with(two(), (0..3).map(|_| rpc_420("FLOOD_WAIT_1")).collect()).await;
        assert!(matches!(result, Err(Error::Rpc(e)) if e.is("FLOOD_WAIT")));
        assert_eq!(sends, 3);
        let (result, sends) = ping_with(two(), (0..2).map(|_| rpc_420("FLOOD_WAIT_1")).collect()).await;
        assert!(result.is_ok());
        assert_eq!(sends, 3);
    }

    #[tokio::test(start_paused = true)]
    async fn zero_flood_sleeps_hand_every_wait_to_the_caller() {
        let none = Options::new().retry(Retry::new(AutoSleep::new().tries(0)));
        let (result, sends) = ping_with(none, vec![rpc_420("FLOOD_WAIT_1")]).await;
        assert!(matches!(result, Err(Error::Rpc(e)) if e.is("FLOOD_WAIT")));
        assert_eq!(sends, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unreadable_answer_goes_to_the_policy_and_keeps_the_count() {
        struct Again(Arc<std::sync::Mutex<Vec<u32>>>);
        impl RetryPolicy for Again {
            fn should_retry(&self, ctx: &RetryContext<'_>) -> ControlFlow<(), Duration> {
                self.0.lock().unwrap().push(ctx.fail_count);
                if ctx.fail_count < 3 { ControlFlow::Continue(Duration::ZERO) } else { ControlFlow::Break(()) }
            }
        }
        let garbage = || Ok(vec![0xff; 4]);
        for (replies, ok) in [(vec![garbage(), garbage()], true), (vec![garbage(), garbage(), garbage()], false)] {
            let (asked, sends) = (Arc::default(), replies.len() + usize::from(ok));
            let (result, sent) = ping_with(with_policy(Again(Arc::clone(&asked))), replies).await;
            assert_eq!((result.is_ok(), sent), (ok, sends));
            assert_eq!(*asked.lock().unwrap(), if ok { vec![1, 2] } else { vec![1, 2, 3] });
        }
    }

    fn with_policy(policy: impl RetryPolicy) -> Options {
        Options::new().retry(Retry::new(policy))
    }

    fn interdc() -> Result<Vec<u8>> {
        Err(Error::Rpc(RpcError::parse(500, "INTERDC_1_CALL_RICH_ERROR")))
    }

    fn sent_ok() -> Result<Vec<u8>> {
        Ok(base::Updates::UpdatesTooLong.to_bytes())
    }

    fn message() -> functions::messages::SendMessage {
        functions::messages::SendMessage::new(base::InputPeer::InputPeerSelf, "hi".into(), 7)
    }

    fn bodies(sent: &mut mpsc::UnboundedReceiver<Vec<u8>>) -> Vec<Vec<u8>> {
        std::iter::from_fn(|| sent.try_recv().ok()).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn an_error_between_data_centers_sends_the_same_bytes_again() {
        let message = message();
        let (client, mut sent) = Client::scripted_raw(vec![interdc(), interdc(), interdc(), sent_ok()]);
        let start = Instant::now();
        assert!(client.invoke(&message).await.is_ok());
        assert_eq!(start.elapsed(), Duration::from_secs(1 + 2 + 4));
        assert_eq!(bodies(&mut sent), vec![message.to_bytes(); 4]);

        // The error of the last try goes to the caller.
        let (client, mut sent) = Client::scripted_raw((0..5).map(|_| interdc()).collect());
        let result = client.invoke(&message).await;
        assert!(matches!(&result, Err(e) if e.is("INTERDC_1_CALL_RICH_ERROR")), "{result:?}");
        assert_eq!(bodies(&mut sent), vec![message.to_bytes(); 4]);

        // A caller's own policy decides instead.
        let (mut client, mut sent) = Client::scripted_raw(vec![interdc(), sent_ok()]);
        client.set_options(with_policy(NoRetries));
        let result = client.invoke(&message).await;
        assert!(matches!(&result, Err(e) if e.is("INTERDC_1_CALL_RICH_ERROR")), "{result:?}");
        assert_eq!(count(&mut sent), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn an_error_between_data_centers_fails_any_other_request_at_once() {
        async fn sent_once<R: RemoteCall>(request: R) {
            let (client, mut sent) = Client::scripted_raw(vec![interdc(), sent_ok()]);
            let error = client.invoke(&request).await.err();
            assert!(error.is_some_and(|e| e.is("INTERDC_1_CALL_RICH_ERROR")), "{}", R::NAME);
            assert_eq!(count(&mut sent), 1, "{}", R::NAME);
        }
        let peer = base::InputPeer::InputPeerSelf;
        sent_once(functions::messages::CreateForumTopic::new(peer, "topic".into(), 7)).await;
        sent_once(functions::channels::CreateChannel::new("title".into(), "about".into())).await;
        // A wrapper made by hand is asked about under its own name.
        sent_once(functions::InvokeWithBusinessConnection { connection_id: "c".into(), query: message() }).await;
    }

    /// A client in Bot API mode under `policy`, or the default one, whose server gives `answers` once it's started.
    #[cfg(feature = "bot-api")]
    async fn over_bot_api(
        policy: Option<AutoSleep>,
        mut answers: Vec<serde_json::Value>,
    ) -> (Client, crate::bot_api::test_api::TestApi) {
        use crate::bot_api::test_api::{TestApi, ok};
        answers.insert(0, ok(serde_json::json!({ "id": 99, "is_bot": true, "first_name": "Bot" })));
        let mut api = TestApi::start(answers).await;
        let mut builder = Client::builder("interdc", 1, "hash").bot_api("1:token").bot_api_url(&api.url);
        if let Some(policy) = policy {
            builder = builder.retry_policy(policy);
        }
        let client = builder.start().await.unwrap();
        assert_eq!(api.call().await.0, "getMe");
        (client, api)
    }

    // The Bot API has no `random_id`, so a second POST would be a second message.
    #[cfg(feature = "bot-api")]
    #[tokio::test]
    async fn an_error_between_data_centers_posts_nothing_again_over_the_bot_api() {
        use serde_json::json;

        use crate::bot_api::test_api::ok;
        let failed =
            || json!({ "ok": false, "error_code": 500, "description": "Internal Server Error: INTERDC_1_CALL_ERROR" });
        let chat = json!({ "id": -5, "type": "group", "title": "Group" });
        let posted = |id| ok(json!({ "message_id": id, "date": 1, "chat": chat, "text": "hi" }));

        for policy in [None, Some(AutoSleep::new())] {
            let (client, mut api) = over_bot_api(policy, vec![failed(), ok(json!(true))]).await;
            let error = client.send_message(-5, "hi").await.err();
            assert!(error.is_some_and(|e| e.is("INTERDC_1_CALL_ERROR")));
            assert_eq!(api.call().await.0, "sendMessage");
            // The next request is this one, so the message was posted once.
            client.set_bot_settings().can_join_groups(false).await.unwrap();
            assert_eq!(api.call().await.0, "setMySettings");
        }

        // The first message went through, and isn't forwarded again for the second one's error.
        let (client, mut api) = over_bot_api(None, vec![posted(7), failed(), ok(json!(true))]).await;
        let error = client.forward_messages(-5, -6, &[1, 2]).await.err();
        assert!(error.is_some_and(|e| e.is("INTERDC_1_CALL_ERROR")));
        for id in [1, 2] {
            let (method, body) = api.call().await;
            assert_eq!((method.as_str(), &body["message_id"]), ("forwardMessage", &json!(id)));
        }
        client.set_bot_settings().can_join_groups(false).await.unwrap();
        assert_eq!(api.call().await.0, "setMySettings");
    }

    // The Bot API forwards messages one by one, and the ones before the FLOOD_WAIT are in the chat already.
    #[cfg(feature = "bot-api")]
    #[tokio::test]
    async fn a_forward_goes_on_after_a_flood_wait_over_the_bot_api() {
        use serde_json::json;

        use crate::bot_api::test_api::ok;
        let flood = || {
            let parameters = json!({ "retry_after": 1 });
            let description = "Too Many Requests: retry after 1";
            json!({ "ok": false, "error_code": 429, "description": description, "parameters": parameters })
        };
        let chat = json!({ "id": -5, "type": "group", "title": "Group" });
        let posted = |id| ok(json!({ "message_id": id, "date": 1, "chat": chat, "text": "hi" }));

        let answers = vec![posted(7), flood(), posted(8), flood(), posted(9), posted(10)];
        let (client, mut api) = over_bot_api(None, answers).await;
        let sent = client.forward_messages(-5, -6, &[1, 2, 3]).await.unwrap();
        assert_eq!(sent.iter().map(|m| m.id).collect::<Vec<_>>(), [7, 8, 9]);
        // Another forward of the same message starts afresh.
        client.forward_messages(-5, -6, &[1]).await.unwrap();
        for id in [1, 2, 2, 3, 3, 1] {
            let (method, body) = api.call().await;
            assert_eq!((method.as_str(), &body["message_id"]), ("forwardMessage", &json!(id)));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_error_between_data_centers_sends_a_business_message_again() {
        // At home, plainly and with updates off, then on the connection's own DC.
        let (client, mut sent) = Client::scripted_raw(vec![interdc(), sent_ok()]);
        client.0.caches.know_business("c", 7, 2);
        client.invoke_business(Some("c"), message()).await.unwrap();
        let call = functions::InvokeWithBusinessConnection { connection_id: "c".into(), query: message() };
        assert_eq!(bodies(&mut sent), vec![call.to_bytes(); 2]);

        let (mut client, mut sent) = Client::scripted_raw(vec![interdc(), sent_ok()]);
        client.set_options(Options::new().no_updates(true));
        client.0.caches.know_business("c", 7, 2);
        client.invoke_business(Some("c"), message()).await.unwrap();
        let query = functions::InvokeWithoutUpdates { query: message() };
        let quiet = functions::InvokeWithBusinessConnection { connection_id: "c".into(), query };
        assert_eq!(bodies(&mut sent), vec![quiet.to_bytes(); 2]);

        let (client, _home, mut away, _foreign) = with_foreign(Vec::new(), vec![interdc(), sent_ok()]);
        client.0.caches.know_business("c", 7, FOREIGN_DC);
        client.invoke_business(Some("c"), message()).await.unwrap();
        assert_eq!(bodies(&mut away), vec![on_file_connection(&client, call); 2]);
    }

    #[tokio::test(start_paused = true)]
    async fn no_retries_hands_back_the_first_flood() {
        let (result, sends) = ping_with(with_policy(NoRetries), vec![rpc_420("FLOOD_WAIT_1")]).await;
        assert!(matches!(result, Err(Error::Rpc(e)) if e.is("FLOOD_WAIT")));
        assert_eq!(sends, 1);
    }

    // Retries twice after a second, and writes down what it was told each time.
    type Asked = (&'static str, u32, Duration, Option<Duration>);
    struct Watching(Arc<std::sync::Mutex<Vec<Asked>>>);

    impl RetryPolicy for Watching {
        fn should_retry(&self, ctx: &RetryContext<'_>) -> ControlFlow<(), Duration> {
            self.0.lock().unwrap().push((ctx.request, ctx.fail_count, ctx.slept_so_far, ctx.flood_wait));
            if ctx.fail_count <= 2 { ControlFlow::Continue(Duration::from_secs(1)) } else { ControlFlow::Break(()) }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_custom_policy_sees_the_request_name_and_counts() {
        let seen = Arc::default();
        let floods = (0..3).map(|_| rpc_420("FLOOD_WAIT_9")).collect();
        let start = Instant::now();
        let (result, sends) = ping_with(with_policy(Watching(Arc::clone(&seen))), floods).await;
        assert!(matches!(result, Err(Error::Rpc(e)) if e.is("FLOOD_WAIT")));
        // The policy's own wait was slept, not Telegram's.
        assert_eq!((sends, start.elapsed()), (3, Duration::from_secs(2)));
        let nine = Some(Duration::from_secs(9));
        let second = Duration::from_secs(1);
        let expected = [("ping", 1, Duration::ZERO, nine), ("ping", 2, second, nine), ("ping", 3, second * 2, nine)];
        assert_eq!(*seen.lock().unwrap(), expected);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wrapped_request_is_named_by_the_request_inside() {
        let seen = Arc::default();
        let (mut client, _sent) = Client::scripted_raw(vec![rpc_420("FLOOD_WAIT_9"), Ok(true.to_bytes())]);
        client.set_options(with_policy(Watching(Arc::clone(&seen))));
        client.0.caches.know_business("c", 7, 2);
        client.invoke_business(Some("c"), functions::account::UpdateStatus { offline: true }).await.unwrap();
        assert_eq!(seen.lock().unwrap()[0].0, "account.updateStatus");
    }

    #[tokio::test(start_paused = true)]
    async fn only_real_waits_within_the_threshold_are_slept() {
        let caller_gets = [
            "FLOOD_WAIT_61",
            "2FA_CONFIRM_WAIT_604800",
            "PREMIUM_SUB_ACTIVE_UNTIL_1700000000",
            "STORY_SEND_FLOOD_60",
            "FROZEN_METHOD_INVALID",
            "ADDRESS_INVALID",
        ];
        for name in caller_gets {
            let (result, sends) = ping(vec![rpc_420(name)]).await;
            assert!(result.is_err() && sends == 1, "{name}");
        }
        for name in ["SLOWMODE_WAIT_10", "FLOOD_PREMIUM_WAIT_5", "FLOOD_TEST_PHONE_WAIT_3", "FLOOD_SKIP_FAILED_WAIT"] {
            let (result, sends) = ping(vec![rpc_420(name)]).await;
            assert!(result.is_ok() && sends == 2, "{name}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_caller_timeout_ends_the_flood_sleep() {
        let pong = Ok(types::Pong { msg_id: 0, ping_id: 7 }.to_bytes());
        let (client, mut sent) = Client::scripted_raw(vec![rpc_420("FLOOD_WAIT_30"), pong]);
        let call = client.invoke(&functions::Ping { ping_id: 7 });
        assert!(tokio::time::timeout(Duration::from_secs(10), call).await.is_err());
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(count(&mut sent), 1);
    }

    const CATEGORIES: [RateCategory; 7] = [Message, Media, Query, Admin, Bulk, Account, Global];

    // One request's worth of every bucket, refilling slowly: what's missing afterwards was taken.
    fn limited(client: &mut Client) {
        let limits = CATEGORIES.iter().fold(RateLimits::default(), |limits, &c| limits.limit(c, 0.001, 5.0));
        Arc::get_mut(&mut client.0).unwrap().limiter = Some(RateLimiter::new(&limits));
    }

    fn taken(client: &Client) -> Vec<RateCategory> {
        let limiter = client.rate_limiter().unwrap();
        CATEGORIES.into_iter().filter(|&category| limiter.available(category) < 4.5).collect()
    }

    fn set_typing() -> functions::messages::SetTyping {
        functions::messages::SetTyping {
            peer: base::InputPeer::InputPeerSelf,
            top_msg_id: None,
            action: ChatAction::Typing.write(),
        }
    }

    #[tokio::test]
    async fn business_calls_use_the_inner_name() {
        let (mut client, _sent) = Client::scripted_raw(vec![Ok(true.to_bytes())]);
        limited(&mut client);
        client.0.caches.know_business("c", 7, 2);
        client.invoke_business(Some("c"), set_typing()).await.unwrap();
        // `messages.setTyping` is an admin call; the wrapper's own name would have counted as a query.
        assert_eq!(taken(&client), [Admin, Global]);
    }

    #[cfg(feature = "unstable-raw")]
    #[tokio::test]
    async fn business_wrapper_sends_through_the_connection() {
        let (client, mut sent) = Client::scripted_raw(vec![Ok(true.to_bytes())]);
        client.0.caches.know_business("c", 7, 2);
        assert!(client.business("c").invoke(&set_typing()).await.unwrap());
        assert_eq!(sent.try_recv().unwrap(), business_typing().to_bytes());
    }

    #[test]
    fn generated_structs_with_flags_have_new_and_optional_only_ones_default() {
        use crate::raw::Identifiable;

        let send = functions::messages::SendMessage::new(base::InputPeer::InputPeerSelf, "hi".into(), 7);
        assert!(!send.silent && send.reply_to.is_none() && send.entities.is_none() && send.rich_message.is_none());
        let mut expected = functions::messages::SendMessage::CONSTRUCTOR_ID.to_bytes();
        0u32.serialize(&mut expected);
        base::InputPeer::InputPeerSelf.serialize(&mut expected);
        String::from("hi").serialize(&mut expected);
        7i64.serialize(&mut expected);
        assert_eq!(send.to_bytes(), expected);

        let header = types::MessageReplyHeader::new();
        assert_eq!(header, types::MessageReplyHeader::default());
        assert!(!header.forum_topic && header.reply_to_msg_id.is_none());
    }

    #[tokio::test]
    async fn file_parts_and_difference_are_not_limited() {
        let replies = (0..4).map(|_| Ok(true.to_bytes())).collect();
        let (mut client, _sent) = Client::scripted_raw(replies);
        limited(&mut client);
        let session = client.session();
        // File parts go to their connection, and the dispatcher's getDifference straight to the session.
        let timeout = crate::session::transfer::MIN_PART_TIMEOUT;
        client.invoke_file_part(&session, &set_typing(), timeout, Pace::default()).await.unwrap();
        session.invoke(&set_typing()).await.unwrap();
        assert!(taken(&client).is_empty());

        // A plain call does take tokens, once, whether or not it's addressed to the home DC.
        client.invoke(&set_typing()).await.unwrap();
        assert_eq!(taken(&client), [Admin, Global]);
        client.invoke_in_dc(session.dc_id(), &set_typing()).await.unwrap();
        let limiter = client.rate_limiter().unwrap();
        assert_eq!((limiter.available(Admin).round(), limiter.available(Global).round()), (3.0, 3.0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_slowmode_wait_holds_back_only_its_chat() {
        let (mut client, _sent) = Client::scripted_raw(vec![rpc_420("SLOWMODE_WAIT_3"), Ok(true.to_bytes())]);
        let limits = RateLimits::default().per_chat(ChatRateLimits::default());
        Arc::get_mut(&mut client.0).unwrap().limiter = Some(RateLimiter::new(&limits));
        let start = Instant::now();
        assert!(client.invoke_for_chat(-5, &set_typing()).await.unwrap());
        // The call slept the wait off and went again by itself.
        assert_eq!(start.elapsed(), Duration::from_secs(3));
        let limiter = client.rate_limiter().unwrap();
        assert!(limiter.try_acquire_chat(Message, 7), "another chat was held back");
        assert!(!limiter.try_acquire_chat(Message, -5));
        // The next call to the group waits a token's time past the wait, so it doesn't meet the same one.
        limiter.acquire_chat(Message, -5).await;
        assert_eq!(start.elapsed(), Duration::from_secs(4));
    }

    #[tokio::test(start_paused = true)]
    async fn a_flood_wait_handed_back_holds_its_chat_no_longer() {
        let (mut client, _sent) = Client::scripted_raw(vec![rpc_420("FLOOD_WAIT_3600"), Ok(true.to_bytes())]);
        let limits = RateLimits::default().per_chat(ChatRateLimits::default());
        Arc::get_mut(&mut client.0).unwrap().limiter = Some(RateLimiter::new(&limits));
        client.set_options(with_policy(NoRetries));
        let result = client.invoke_for_chat(7, &set_typing()).await;
        assert!(matches!(&result, Err(Error::Rpc(e)) if e.is("FLOOD_WAIT")), "{result:?}");
        // The caller has the wait and decides; the chat only keeps its own pace.
        let next = tokio::time::timeout(Duration::from_secs(5), client.invoke_for_chat(7, &set_typing())).await;
        assert!(matches!(next, Ok(Ok(true))), "{next:?}");
    }

    #[tokio::test]
    async fn a_moved_business_call_waits_on_the_limiter_once() {
        let migrate = Err(Error::Rpc(RpcError::parse(303, "USER_MIGRATE_4")));
        let (mut client, _home, _away, _foreign) = with_foreign(vec![migrate], vec![Ok(true.to_bytes())]);
        limited(&mut client);
        client.0.caches.know_business("c", 7, 2);
        client.invoke_business(Some("c"), set_typing()).await.unwrap();
        // Sent twice, home and then where the answer said, but one call: one token of each.
        let limiter = client.rate_limiter().unwrap();
        assert_eq!((limiter.available(Admin).round(), limiter.available(Global).round()), (4.0, 4.0));
    }

    fn quiet_client(replies: usize) -> (Client, mpsc::UnboundedReceiver<Vec<u8>>) {
        let pong = || Ok(types::Pong { msg_id: 0, ping_id: 7 }.to_bytes());
        let (mut client, sent) = Client::scripted_raw((0..replies).map(|_| pong()).collect());
        client.set_options(Options::new().no_updates(true));
        (client, sent)
    }

    #[tokio::test]
    async fn no_updates_wraps_every_call() {
        let (client, mut sent) = quiet_client(1);
        let wrapped = functions::InvokeWithoutUpdates { query: functions::Ping { ping_id: 7 } };
        client.invoke(&functions::Ping { ping_id: 7 }).await.unwrap();
        assert_eq!(sent.try_recv().unwrap(), wrapped.to_bytes());
    }

    #[tokio::test]
    async fn takeout_wraps_outside() {
        let (client, mut sent) = quiet_client(1);
        let takeout = Client(client.0.clone(), Some(7));
        takeout.invoke(&functions::Ping { ping_id: 7 }).await.unwrap();
        let wrapped = functions::InvokeWithTakeout {
            takeout_id: 7,
            query: functions::InvokeWithoutUpdates { query: functions::Ping { ping_id: 7 } },
        };
        assert_eq!(sent.try_recv().unwrap(), wrapped.to_bytes());
    }

    fn auto_client(replies: usize, no_updates: bool) -> (Client, mpsc::UnboundedReceiver<Vec<u8>>) {
        let (mut client, sent) = Client::scripted_raw((0..replies).map(|_| Ok(true.to_bytes())).collect());
        client.set_options(Options::new().no_updates(no_updates));
        Arc::get_mut(&mut client.0).unwrap().auto_no_updates = true;
        (client, sent)
    }

    fn status() -> functions::account::UpdateStatus {
        functions::account::UpdateStatus { offline: true }
    }

    #[tokio::test]
    async fn auto_wraps_reads_not_writes() {
        let (client, mut sent) = auto_client(2, false);
        client.invoke(&set_typing()).await.unwrap();
        client.invoke(&status()).await.unwrap();
        assert_eq!(sent.try_recv().unwrap(), functions::InvokeWithoutUpdates { query: set_typing() }.to_bytes());
        assert_eq!(sent.try_recv().unwrap(), status().to_bytes());
    }

    #[tokio::test]
    async fn business_and_takeout_use_the_inner_name() {
        let (client, mut sent) = auto_client(2, false);
        client.0.caches.know_business("c", 7, 2);
        client.invoke_business(Some("c"), set_typing()).await.unwrap();
        let business = functions::InvokeWithBusinessConnection {
            connection_id: "c".into(),
            query: functions::InvokeWithoutUpdates { query: set_typing() },
        };
        assert_eq!(sent.try_recv().unwrap(), business.to_bytes());

        // A takeout holds the quiet request, and the request inside a takeout is still judged by its own name.
        let takeout = Client(client.0.clone(), Some(7));
        takeout.invoke(&set_typing()).await.unwrap();
        let wrapped = functions::InvokeWithTakeout {
            takeout_id: 7,
            query: functions::InvokeWithoutUpdates { query: set_typing() },
        };
        assert_eq!(sent.try_recv().unwrap(), wrapped.to_bytes());
    }

    #[tokio::test]
    async fn service_calls_are_never_auto_wrapped() {
        let pong = types::Pong { msg_id: 0, ping_id: 7 }.to_bytes();
        let (mut client, mut sent) = Client::scripted_raw(vec![Ok(pong)]);
        Arc::get_mut(&mut client.0).unwrap().auto_no_updates = true;
        client.invoke(&functions::Ping { ping_id: 7 }).await.unwrap();
        assert_eq!(sent.try_recv().unwrap(), functions::Ping { ping_id: 7 }.to_bytes());
    }

    #[tokio::test]
    async fn no_updates_wins_over_auto() {
        let (client, mut sent) = auto_client(1, true);
        client.invoke(&status()).await.unwrap();
        assert_eq!(sent.try_recv().unwrap(), functions::InvokeWithoutUpdates { query: status() }.to_bytes());
    }

    #[tokio::test]
    async fn a_field_too_long_for_tl_is_an_invalid_argument() {
        let (client, mut sent) = Client::recording_raw();
        let text = "a".repeat(16 << 20);
        let result = client.send_message(crate::types::PeerRef::Me, text.as_str()).await;
        assert!(matches!(result, Err(Error::InvalidArgument(_))), "{result:?}");
        assert!(sent.try_recv().is_err());
        // The check is only on for that call: a raw serialization still panics as documented.
        assert!(std::panic::catch_unwind(|| text.as_bytes().to_bytes()).is_err());
    }

    #[tokio::test]
    async fn a_request_over_16_mib_is_an_invalid_argument() {
        let (client, mut sent) = Client::recording_raw();
        // 8 bytes each and no field too long: only the total is over the cap.
        let id = vec![base::InputMessage::InputMessageID(types::InputMessageID { id: 1 }); 2_200_000];
        let result = client.invoke(&functions::messages::GetMessages { id }).await;
        assert!(matches!(result, Err(Error::InvalidArgument(_))), "{result:?}");
        assert!(sent.try_recv().is_err());
    }

    fn business_typing() -> functions::InvokeWithBusinessConnection<functions::messages::SetTyping> {
        functions::InvokeWithBusinessConnection { connection_id: "c".into(), query: set_typing() }
    }

    /// `updateBotBusinessConnect` for the connection `c` of user 7 on `dc_id`.
    fn connected(dc_id: i32) -> base::Update {
        let connection = types::BotBusinessConnection {
            disabled: false,
            connection_id: "c".into(),
            user_id: 7,
            dc_id,
            date: 1,
            rights: None,
        };
        let connection = base::BotBusinessConnection::BotBusinessConnection(Box::new(connection));
        base::Update::UpdateBotBusinessConnect(Box::new(types::UpdateBotBusinessConnect { connection, qts: 0 }))
    }

    /// What `getBotBusinessConnection` answers for that connection.
    fn connection_on(dc_id: i32) -> Vec<u8> {
        base::Updates::UpdateShort(Box::new(types::UpdateShort { update: connected(dc_id), date: 0 })).to_bytes()
    }

    type Sent = mpsc::UnboundedReceiver<Vec<u8>>;

    /// A client at home on DC 2 with a scripted session for `FOREIGN_DC`, which lives as long as the returned one.
    fn with_foreign(home: Vec<Result<Vec<u8>>>, foreign: Vec<Result<Vec<u8>>>) -> (Client, Sent, Sent, Session) {
        let (client, home) = Client::scripted_raw(home);
        let (session, away) = Session::scripted(foreign);
        client.0.transfers.insert(client.dc(FOREIGN_DC).unwrap(), &session);
        (client, home, away, session)
    }

    fn on_file_connection<R: RemoteCall>(client: &Client, request: R) -> Vec<u8> {
        crate::session::init_connection(client.0.api_id, &client.0.options, request).to_bytes()
    }

    #[tokio::test]
    async fn business_calls_go_to_the_connections_dc() {
        let (client, mut home, mut away, _foreign) =
            with_foreign(vec![Ok(connection_on(FOREIGN_DC))], vec![Ok(true.to_bytes()), Ok(true.to_bytes())]);
        for _ in 0..2 {
            client.invoke_business(Some("c"), set_typing()).await.unwrap();
            assert_eq!(away.try_recv().unwrap(), on_file_connection(&client, business_typing()));
        }
        // The connection was fetched once, at home, and the client stayed there.
        let fetch = functions::account::GetBotBusinessConnection { connection_id: "c".into() };
        assert_eq!(home.try_recv().unwrap(), fetch.to_bytes());
        assert!(home.try_recv().is_err());
        assert_eq!(client.session().dc_id(), 2);
    }

    #[tokio::test]
    async fn a_connection_seen_in_an_update_is_not_fetched() {
        let (client, mut home, mut away, _foreign) = with_foreign(vec![Ok(true.to_bytes())], Vec::new());
        client.0.caches.observe(&connected(2), &Arc::default());
        client.invoke_business(Some("c"), set_typing()).await.unwrap();
        assert_eq!(home.try_recv().unwrap(), business_typing().to_bytes());
        assert!(home.try_recv().is_err() && away.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_migrate_answer_moves_the_connection_not_the_client() {
        let migrate = Err(Error::Rpc(RpcError::parse(303, "USER_MIGRATE_4")));
        let (client, mut home, mut away, _foreign) =
            with_foreign(vec![migrate], vec![Ok(true.to_bytes()), Ok(true.to_bytes())]);
        client.0.caches.know_business("c", 7, 2);
        client.invoke_business(Some("c"), set_typing()).await.unwrap();
        assert_eq!(home.try_recv().unwrap(), business_typing().to_bytes());
        assert_eq!(away.try_recv().unwrap(), on_file_connection(&client, business_typing()));
        assert_eq!(client.session().dc_id(), 2);

        // The next call goes straight to the DC the answer named.
        client.invoke_business(Some("c"), set_typing()).await.unwrap();
        assert!(home.try_recv().is_err());
        assert_eq!(away.try_recv().unwrap(), on_file_connection(&client, business_typing()));
    }

    #[tokio::test]
    async fn a_business_call_moves_only_once() {
        let migrate = |dc: i32| Err(Error::Rpc(RpcError::parse(303, &format!("USER_MIGRATE_{dc}"))));
        let (client, _home, mut away, _foreign) = with_foreign(vec![migrate(FOREIGN_DC)], vec![migrate(5)]);
        client.0.caches.know_business("c", 7, 2);
        let result = client.invoke_business(Some("c"), set_typing()).await;
        assert!(matches!(&result, Err(Error::Rpc(e)) if e.value == Some(5)), "{result:?}");
        assert_eq!(std::iter::from_fn(|| away.try_recv().ok()).count(), 1);
    }
}
