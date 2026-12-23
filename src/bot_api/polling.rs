//! The `getUpdates` long poll that feeds the dispatcher of a client in Bot API mode while it runs, and the queueing
//! of one update it shares with the webhook receiver.

use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::bridge::Transport;
use super::convert::{self, Peers, int};
use super::raw::types as bot;
use crate::Client;
use crate::enums::ClientEvent;
use crate::errors::Error;
use crate::raw::{base, types};
use crate::session::Incoming;
use crate::session::internals::now;

/// How long one `getUpdates` waits for an update. The HTTP request may take this long beyond the client's timeout,
/// so a short timeout doesn't cut every quiet poll.
const POLL_WAIT: Duration = Duration::from_secs(50);
/// The longest wait after failed polls in a row.
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// How long without a conflict before the next one is reported as a new one. Longer than two pollers taking turns go
/// between conflicts, each waiting [`MAX_BACKOFF`] at most.
const CONFLICT_QUIET: Duration = Duration::from_secs(5 * 60);
/// How many failed polls with none that worked between them are reported: one or two are a blip the backoff gets
/// past. A conflict with another poller, which has its own report, and a wait Telegram asks for don't count.
const FAILURES_REPORTED: u32 = 3;
/// The longest the end of a run waits for Telegram to confirm the updates it took.
const CONFIRM_WAIT: Duration = Duration::from_secs(5);
/// How far past the deadline of `stop_with_timeout` that may go: a request or two, as handlers often end right at it.
const CONFIRM_GRACE: Duration = Duration::from_secs(1);
/// The kinds of update the bridge turns into TL ones; `getUpdates` leaves the others out, and `setWebhook` too unless
/// told otherwise. Every kind `Update` can carry has a handler, so every one is asked for.
pub(super) const ALLOWED: [&str; 29] = [
    "message",
    "edited_message",
    "channel_post",
    "edited_channel_post",
    "business_connection",
    "business_message",
    "edited_business_message",
    "deleted_business_messages",
    "guest_message",
    "message_reaction",
    "message_reaction_count",
    "inline_query",
    "chosen_inline_result",
    "callback_query",
    "widget_query",
    "shared_widget_query",
    "shipping_query",
    "pre_checkout_query",
    "purchased_paid_media",
    "poll",
    "poll_answer",
    "my_chat_member",
    "chat_member",
    "chat_join_request",
    "chat_boost",
    "removed_chat_boost",
    "managed_bot",
    "subscription",
    "stopped_message_generation",
];

tokio::task_local! {
    /// Set in the task of a run a webhook feeds ([`Webhook::run`](super::Webhook::run)), which mustn't poll. Being
    /// the run's own, it can't make another run, started at the same moment elsewhere, skip polling.
    pub(super) static WEBHOOK_FED: ();
}

/// An update as `getUpdates` or a webhook request brought it.
pub(crate) enum Polled {
    Update(Box<bot::Update>),
    /// JSON this client can't read as an update, with its id, if it has one, and its length.
    Unreadable {
        id: Option<i64>,
        len: usize,
    },
}

impl Polled {
    pub(super) fn read(value: Value) -> Polled {
        match bot::Update::deserialize(&value) {
            Ok(update) => Polled::Update(Box::new(update)),
            Err(_) => {
                let id = value.get("update_id").and_then(Value::as_i64);
                Polled::Unreadable { id, len: value.to_string().len() }
            }
        }
    }

    pub(super) fn id(&self) -> Option<i64> {
        match self {
            Polled::Update(update) => Some(update.update_id),
            Polled::Unreadable { id, .. } => *id,
        }
    }
}

/// The poll one `run` drives; dropping it stops the poll.
pub(crate) struct Polling {
    client: Client,
    task: JoinHandle<()>,
    transport: Arc<Transport>,
}

impl Polling {
    /// Ends the poll once the dispatcher stopped, and returns what had ended it for good, if anything had. Otherwise
    /// it confirms the updates the dispatcher took, which the next poll would have done: Telegram would send them to
    /// the next process again, and one of them may be the command that stops the bot.
    pub(crate) async fn finish(mut self) -> Option<Error> {
        // Waited for, as a poll still winding down holds room of the queue that `confirm` counts.
        self.task.abort();
        let _ = (&mut self.task).await;
        let failure = self.transport.failed.lock().unwrap_or_else(PoisonError::into_inner).take();
        if failure.is_none() {
            let longest = Instant::now() + CONFIRM_WAIT;
            let deadline = *self.client.0.stop_deadline.lock().unwrap_or_else(PoisonError::into_inner);
            let deadline = deadline.and_then(|deadline| deadline.checked_add(CONFIRM_GRACE));
            let until = deadline.map_or(longest, |deadline| longest.min(deadline));
            confirm(&self.transport, until).await;
        }
        failure
    }
}

/// Confirms to Telegram the updates the dispatcher took and no poll has confirmed yet, but none still queued: those
/// come again. It is tried once and given up at `until`: a run mustn't hang on its way out, nor fail for this, and the
/// worst is that they come again too.
async fn confirm(transport: &Transport, until: Instant) {
    let waiting = transport.updates.max_capacity() - transport.updates.capacity();
    let offset = {
        let queued = transport.queued.lock().unwrap_or_else(PoisonError::into_inner);
        let first_waiting = queued.len().checked_sub(waiting).and_then(|taken| queued.get(taken));
        match (waiting, first_waiting) {
            (0, _) => transport.handed.load(Ordering::Acquire),
            (_, Some(&id)) => id,
            (_, None) => return,
        }
    };
    if offset == transport.confirmed.load(Ordering::Acquire) {
        return;
    }
    let body = json!({ "offset": offset, "limit": 1, "timeout": 0 });
    if let Ok(Ok(_)) = tokio::time::timeout_at(until, transport.api.get_updates(&body, Duration::ZERO)).await {
        transport.confirmed.store(offset, Ordering::Release);
    }
}

impl Drop for Polling {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Starts polling for a client in Bot API mode, until `stop`; `None` for any other client, and for a run a webhook
/// feeds ([`Webhook::run`](super::Webhook::run)). A poll Telegram refuses for good leaves its error for
/// [`Polling::finish`] and stops the client, so `run` ends once the handlers already running are done, as after a
/// `stop`.
pub(crate) fn poll(client: &Client) -> Option<Polling> {
    let transport = client.0.bot_api.clone()?;
    if WEBHOOK_FED.try_with(|_| ()).is_ok() {
        return None;
    }
    let stop = client.0.stop.subscribe();
    let catch_up = client.0.catch_up;
    // Weak, so the poll never keeps the client alive.
    let inner = Arc::downgrade(&client.0);
    let polled = transport.clone();
    let task = tokio::spawn(async move {
        tokio::select! {
            () = stopped(stop) => {}
            failed = take_updates(&polled, catch_up) => {
                let Some(error) = failed else { return };
                *polled.failed.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
                if let Some(inner) = inner.upgrade() {
                    inner.stop.send_replace(true);
                }
            }
        }
    });
    Some(Polling { client: client.clone(), task, transport })
}

async fn stopped(mut stop: watch::Receiver<bool>) {
    drop(stop.wait_for(|stopped| *stopped).await);
}

/// Polls until the dispatcher is gone, `None`, or Telegram refuses the bot for good, with that error. Without
/// catch-up, the first poll of a client asks for the newest update alone, which confirms every older one to
/// Telegram, and skips it too, as an MTProto bot starting without catch-up does.
async fn take_updates(transport: &Transport, catch_up: bool) -> Option<Error> {
    let mut skip = !catch_up && transport.handed.load(Ordering::Acquire) == 0;
    let mut failures = 0u32;
    let mut unheard = 0u32;
    let mut last_conflict = None;
    loop {
        // A poll confirms to Telegram every update below its offset, so it first waits until the dispatcher took
        // every queued update. One still queued when `run` stops is taken by the next `run`, and confirmed then.
        if !drained(transport).await {
            return None;
        }
        transport.queued.lock().unwrap_or_else(PoisonError::into_inner).clear();
        let offset = transport.handed.load(Ordering::Acquire);
        let (body, hold) = if skip {
            (json!({ "offset": -1, "limit": 1, "timeout": 0 }), Duration::ZERO)
        } else {
            (json!({ "offset": offset, "timeout": POLL_WAIT.as_secs(), "allowed_updates": ALLOWED }), POLL_WAIT)
        };
        let updates = match transport.api.get_updates(&body, hold).await {
            Ok(updates) => updates,
            Err(error) if fatal(&error) => return Some(error),
            Err(error) => {
                let flood_wait = error.flood_wait();
                let conflict = error.rpc().is_some_and(|e| e.code == 409);
                let counts = !conflict && flood_wait.is_none();
                unheard = unheard.saturating_add(u32::from(counts));
                // A client that hears nothing must not look like one nobody writes to.
                let deaf = counts && unheard == FAILURES_REPORTED;
                if deaf || new_conflict(&error, &mut last_conflict) {
                    transport.events.warn(ClientEvent::DifferenceFailed { error: Arc::new(error) });
                }
                backoff(&mut failures, flood_wait).await;
                continue;
            }
        };
        if skip {
            skip = false;
            (failures, unheard) = (0, 0);
            if let Some(last) = updates.last().and_then(Polled::id) {
                transport.handed.store(last.saturating_add(1), Ordering::Release);
            }
            continue;
        }
        transport.confirmed.store(offset, Ordering::Release);
        // After a week without updates Telegram goes on from a random id, which may be below the offset. Asked from
        // the old offset again, it would send the same updates for ever.
        if updates.iter().filter_map(Polled::id).max().is_some_and(|last| last < offset) {
            let first = updates.iter().filter_map(Polled::id).min().unwrap_or(offset);
            transport.handed.store(first, Ordering::Release);
        }
        let count = updates.len();
        for update in updates {
            if !hand_on(transport, update).await {
                return None;
            }
        }
        // A reply whose updates couldn't move the offset (`update_id` missing, say) would be asked for again at
        // once, with the same offset, for ever: it counts as a failed poll and waits as one does. An empty reply is
        // the long poll's own wait and asks again at once.
        if !progressed(offset, transport.handed.load(Ordering::Acquire), count) {
            backoff(&mut failures, None).await;
            continue;
        }
        (failures, unheard) = (0, 0);
    }
}

/// Whether a `getUpdates` reply moved the offset, or carried nothing to move it: no update at all, or one with an
/// id not below what was already handed.
fn progressed(before: i64, after: i64, count: usize) -> bool {
    count == 0 || after != before
}

/// Waits, woken by the queue itself, until the dispatcher took every queued update: all of the queue's room is
/// free again then. `false` once the dispatcher is gone.
async fn drained(transport: &Transport) -> bool {
    transport.updates.reserve_many(transport.updates.max_capacity()).await.is_ok()
}

/// Errors no retry gets past: a token that is wrong or revoked (401, 404), or a webhook taking the updates (409
/// naming it). The other 409, another `getUpdates` ending this one, is a failed poll: Telegram ends whichever poll is
/// open when another comes, so two pollers that overlap, as in a rolling deploy, take turns until one stops instead
/// of both ending for good.
fn fatal(error: &Error) -> bool {
    error.rpc().is_some_and(|e| matches!(e.code, 401 | 404) || (e.code == 409 && e.name.contains("WEBHOOK")))
}

/// Whether `error` says that another `getUpdates` ended this one, for the first time in [`CONFLICT_QUIET`]: someone
/// must stop the other poller, but it ends poll after poll until then, and one report is enough. `last` is when the
/// last conflict came.
fn new_conflict(error: &Error, last: &mut Option<Instant>) -> bool {
    if error.rpc().is_none_or(|e| e.code != 409) {
        return false;
    }
    let now = Instant::now();
    last.replace(now).is_none_or(|last| now.duration_since(last) > CONFLICT_QUIET)
}

/// How long to wait after `failures` failed polls in a row: as long as Telegram asked, or 1, 2, 4… seconds up to
/// [`MAX_BACKOFF`].
fn backoff_wait(failures: u32, flood_wait: Option<Duration>) -> Duration {
    flood_wait.unwrap_or_else(|| Duration::from_secs(1 << failures.min(5)).min(MAX_BACKOFF))
}

async fn backoff(failures: &mut u32, flood_wait: Option<Duration>) {
    let wait = backoff_wait(*failures, flood_wait);
    *failures = failures.saturating_add(1);
    tokio::time::sleep(wait).await;
}

/// Queues one update for the dispatcher and counts it as handed on; `false` once the dispatcher is gone. An update
/// of a kind the bridge doesn't map, or one that doesn't parse, is confirmed with the others all the same; one
/// without its id can't be confirmed, so it is reported and skipped.
async fn hand_on(transport: &Transport, update: Polled) -> bool {
    let id = update.id();
    let Some(queued) = queue(transport, update).await else { return false };
    // Nothing awaited since the send in `queue`, so a poll aborted around here never queues an update it doesn't
    // count.
    if let Some(id) = id {
        if queued {
            transport.queued.lock().unwrap_or_else(PoisonError::into_inner).push_back(id);
        }
        transport.handed.fetch_max(id.saturating_add(1), Ordering::AcqRel);
    }
    true
}

/// Queues one update for the dispatcher, as an MTProto connection would push it: whether there was one to queue, as
/// an update of a kind the bridge doesn't map, or one that doesn't parse, is dropped; `None` once the dispatcher is
/// gone. The send is the last thing awaited, so a caller that cancels this future never has the update queued.
pub(super) async fn queue(transport: &Transport, update: Polled) -> Option<bool> {
    let update = match update {
        Polled::Update(update) => update,
        Polled::Unreadable { len, .. } => {
            // The Bot API sent an update this client can't read: report it as an update that fails to deserialize
            // over MTProto is reported, instead of losing it silently. JSON has no TL constructor id.
            transport.events.emit(ClientEvent::UpdateParseFailed { constructor_id: 0, len });
            return Some(false);
        }
    };
    let message = update.message.as_deref().or(update.edited_message.as_deref());
    let carried = message.or(update.channel_post.as_deref()).or(update.edited_channel_post.as_deref());
    // Kept before the update is queued, so the message the dispatcher builds finds the message it replies to.
    if let Some(message) = carried {
        transport.carry(message);
    }
    if let Some(query) = &update.callback_query {
        transport.press(query);
    }
    let mut peers = Peers::new(transport.me());
    let Some(update) = convert::update(*update, &mut peers) else { return Some(false) };
    let message = match &update {
        base::Update::UpdateNewMessage(u) => Some(&u.message),
        base::Update::UpdateNewChannelMessage(u) => Some(&u.message),
        base::Update::UpdateEditMessage(u) => Some(&u.message),
        base::Update::UpdateEditChannelMessage(u) => Some(&u.message),
        _ => None,
    };
    if let Some(base::Message::Message(message)) = message {
        transport.saw(message);
    }
    let date = int(now());
    let updates = types::Updates { updates: vec![update], users: peers.users, chats: peers.chats, date, seq: 0 };
    let incoming = Incoming { updates: base::Updates::Updates(Box::new(updates)), from_request: false };
    transport.updates.send(incoming).await.is_ok().then_some(true)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::json;
    use tokio::sync::mpsc;

    use super::{
        CONFLICT_QUIET, Polled, Transport, backoff, backoff_wait, confirm, fatal, hand_on, new_conflict, progressed,
        queue, take_updates,
    };
    use crate::bot_api::BotApi;
    use crate::bot_api::test_api::{TestApi, ok};
    use crate::enums::ClientEvent;
    use crate::errors::{Error, RpcError};
    use crate::session::Events;

    #[tokio::test]
    async fn an_update_that_fails_to_parse_is_reported() {
        let events = Arc::new(Events::default());
        let reported = events.record();
        let (updates, _rx) = mpsc::channel(1);
        let transport = Transport::new(BotApi::builder("1:token").build().unwrap(), updates, events);
        // ChatMemberBanned.until_date is required (tools/botapi/spec.json), so this update doesn't parse.
        let missing = json!({
            "update_id": 1,
            "my_chat_member": {
                "chat": { "id": 7, "type": "private" },
                "from": { "id": 7, "is_bot": false, "first_name": "A" },
                "date": 1,
                "old_chat_member": { "status": "member", "user": { "id": 2, "is_bot": true, "first_name": "B" } },
                "new_chat_member": { "status": "kicked", "user": { "id": 2, "is_bot": true, "first_name": "B" } }
            }
        });

        assert_eq!(queue(&transport, Polled::read(missing)).await, Some(false));
        assert!(
            matches!(reported.try_recv().unwrap(), ClientEvent::UpdateParseFailed { constructor_id: 0, .. }),
            "the update was dropped without a word"
        );
        assert!(reported.try_recv().is_err(), "more than one event was emitted");
    }

    #[tokio::test]
    async fn an_update_without_its_id_is_reported() {
        let events = Arc::new(Events::default());
        let reported = events.record();
        let (updates, _rx) = mpsc::channel(1);
        let transport = Transport::new(BotApi::builder("1:token").build().unwrap(), updates, events);
        let nameless = json!({ "message": { "message_id": 1 } });

        assert!(hand_on(&transport, Polled::read(nameless)).await);
        assert!(
            matches!(reported.try_recv().unwrap(), ClientEvent::UpdateParseFailed { constructor_id: 0, .. }),
            "the update was dropped without a word"
        );
        assert!(reported.try_recv().is_err(), "more than one event per poll");
    }

    #[tokio::test]
    async fn another_poller_is_reported_once_while_polling_goes_on() {
        let conflict = json!({
            "ok": false,
            "error_code": 409,
            "description": "Conflict: terminated by other getUpdates request; make sure that only one bot instance is running"
        });
        let mut api = TestApi::start(vec![conflict.clone(), conflict]).await;
        let events = Arc::new(Events::default());
        let reported = events.record();
        let (updates, _rx) = mpsc::channel(1);
        let transport = Transport::new(BotApi::builder("1:token").url(&api.url).build().unwrap(), updates, events);

        // The third poll goes out only after both refused ones were dealt with.
        let third = async {
            for _ in 0..3 {
                assert_eq!(api.call().await.0, "getUpdates");
            }
        };
        tokio::select! {
            ended = take_updates(&transport, true) => panic!("polling ended: {ended:?}"),
            () = third => {}
        }
        let got: Vec<ClientEvent> = reported.try_iter().collect();
        let [ClientEvent::DifferenceFailed { error }] = &got[..] else { panic!("not one report: {got:?}") };
        assert_eq!(error.rpc().map(|e| e.code), Some(409));
    }

    /// A bridge to `api` whose queue holds `room` updates, and the end the dispatcher would take them from.
    fn polled_from(api: &TestApi, room: usize) -> (Transport, mpsc::Receiver<crate::session::Incoming>) {
        let (updates, taken) = mpsc::channel(room);
        let api = BotApi::builder("1:token").url(&api.url).build().unwrap();
        (Transport::new(api, updates, Arc::new(Events::default())), taken)
    }

    fn message(update_id: i64) -> serde_json::Value {
        let chat = json!({ "id": 7, "type": "private", "first_name": "Ann" });
        json!({ "update_id": update_id, "message": { "message_id": 1, "date": 1, "chat": chat, "text": "hi" } })
    }

    #[tokio::test]
    async fn ids_that_start_again_lower_are_asked_from_there() {
        // After a week without updates Telegram's next id is random, so it can be below the last one.
        let polls = vec![ok(json!([message(900)])), ok(json!([message(40), message(41)]))];
        let mut api = TestApi::start(polls).await;
        let (transport, mut taken) = polled_from(&api, 8);
        let offsets = async {
            let mut offsets = Vec::new();
            for _ in 0..3 {
                offsets.push(api.call().await.1["offset"].as_i64().unwrap());
            }
            offsets
        };
        tokio::select! {
            ended = take_updates(&transport, true) => panic!("polling ended: {ended:?}"),
            // The dispatcher takes everything at once.
            () = async { while taken.recv().await.is_some() {} } => panic!("the queue closed"),
            offsets = offsets => assert_eq!(offsets, [0, 901, 42]),
        }
    }

    #[tokio::test]
    async fn one_unreadable_update_costs_only_itself() {
        let events = Arc::new(Events::default());
        let reported = events.record();
        let bad = json!({ "update_id": 2, "message": { "message_id": "not a number" } });
        let mut api = TestApi::start(vec![ok(json!([message(1), bad, message(3)]))]).await;
        let (updates, mut taken) = mpsc::channel(8);
        let transport = Transport::new(BotApi::builder("1:token").url(&api.url).build().unwrap(), updates, events);
        let second = async {
            api.call().await;
            for _ in 0..2 {
                taken.recv().await.unwrap();
            }
            api.call().await.1
        };
        tokio::select! {
            ended = take_updates(&transport, true) => panic!("polling ended: {ended:?}"),
            asked = second => assert_eq!(asked["offset"], 4),
        }
        assert!(matches!(reported.try_recv().unwrap(), ClientEvent::UpdateParseFailed { .. }));
        assert!(reported.try_recv().is_err(), "more than the bad update was reported");
    }

    #[tokio::test]
    async fn polls_that_keep_failing_are_reported_once() {
        let failed = json!({ "ok": false, "error_code": 500, "description": "Internal Server Error" });
        let mut api = TestApi::start(vec![failed.clone(), failed.clone(), failed.clone(), failed]).await;
        let events = Arc::new(Events::default());
        let reported = events.record();
        let (updates, _taken) = mpsc::channel(1);
        let transport = Transport::new(BotApi::builder("1:token").url(&api.url).build().unwrap(), updates, events);
        let polls = async {
            for _ in 0..4 {
                api.call().await;
            }
        };
        tokio::select! {
            ended = take_updates(&transport, true) => panic!("polling ended: {ended:?}"),
            () = polls => {}
        }
        let got: Vec<ClientEvent> = reported.try_iter().collect();
        assert!(matches!(&got[..], [ClientEvent::DifferenceFailed { .. }]), "{got:?}");
    }

    #[tokio::test]
    async fn a_flood_wait_among_failing_polls_does_not_hide_them() {
        let failed = json!({ "ok": false, "error_code": 500, "description": "Internal Server Error" });
        let flood = json!({
            "ok": false,
            "error_code": 429,
            "description": "Too Many Requests: retry after 1",
            "parameters": { "retry_after": 1 }
        });
        // Polls past these are left open, so an event can only be about one of them.
        let api = TestApi::start(vec![failed.clone(), failed.clone(), flood, failed]).await;
        let events = Arc::new(Events::default());
        let reported = events.record();
        let (updates, _taken) = mpsc::channel(1);
        let transport = Transport::new(BotApi::builder("1:token").url(&api.url).build().unwrap(), updates, events);
        let report = async {
            loop {
                if let Ok(event) = reported.try_recv() {
                    return event;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::select! {
            ended = take_updates(&transport, true) => panic!("polling ended: {ended:?}"),
            // The polls take 4 s in all.
            event = tokio::time::timeout(Duration::from_secs(20), report) => {
                let event = event.expect("three failed polls weren't reported");
                assert!(matches!(event, ClientEvent::DifferenceFailed { .. }), "{event:?}");
            }
        }
    }

    #[tokio::test]
    async fn the_end_of_a_run_confirms_what_was_taken_and_nothing_still_queued() {
        let mut api = TestApi::start(vec![ok(json!([])), ok(json!([]))]).await;
        let (transport, mut taken) = polled_from(&api, 8);
        for id in [5, 6, 7] {
            assert!(hand_on(&transport, Polled::read(message(id))).await);
        }
        let soon = || tokio::time::Instant::now() + Duration::from_secs(5);
        taken.recv().await.unwrap();
        confirm(&transport, soon()).await;
        assert_eq!(api.call().await, ("getUpdates".to_owned(), json!({ "offset": 6, "limit": 1, "timeout": 0 })));

        taken.recv().await.unwrap();
        taken.recv().await.unwrap();
        confirm(&transport, soon()).await;
        assert_eq!(api.call().await.1["offset"], 8);
        // Confirmed by now, so a second end asks nothing; the server would leave it unanswered.
        tokio::time::timeout(Duration::from_secs(1), confirm(&transport, soon())).await.expect("asked again");

        // Telegram that doesn't answer holds the end up no longer than it is given.
        assert!(hand_on(&transport, Polled::read(message(8))).await);
        taken.recv().await.unwrap();
        let until = tokio::time::Instant::now() + Duration::from_millis(300);
        tokio::time::timeout(Duration::from_secs(3), confirm(&transport, until)).await.expect("the end hung");
        assert_eq!(api.call().await.1["offset"], 9);
    }

    #[tokio::test(start_paused = true)]
    async fn a_conflict_is_new_again_after_a_quiet_while() {
        let conflict = Error::Rpc(RpcError::new(409, "TERMINATED_BY_OTHER_GETUPDATES_REQUEST", None));
        let mut last = None;
        assert!(!new_conflict(&Error::Timeout, &mut last));
        assert!(new_conflict(&conflict, &mut last));
        // Two waits in a row stay under the quiet time, though they pass it together.
        for _ in 0..2 {
            tokio::time::advance(CONFLICT_QUIET - Duration::from_secs(1)).await;
            assert!(!new_conflict(&conflict, &mut last));
        }
        tokio::time::advance(CONFLICT_QUIET + Duration::from_secs(1)).await;
        assert!(new_conflict(&conflict, &mut last));
    }

    #[test]
    fn a_reply_that_moves_the_offset_nothing_is_no_progress() {
        // An id-less update: the offset stays, so polling would ask for it again at once.
        assert!(!progressed(7, 7, 1));
        // The long poll's own empty answer is not a failed poll.
        assert!(progressed(7, 7, 0));
        // A handed-on update moves the offset.
        assert!(progressed(7, 8, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_poll_without_progress_waits_before_asking_again() {
        let mut failures = 0;
        let mut waiting = Box::pin(backoff(&mut failures, None));
        // A wait, not an immediate retry: a millisecond of the paused clock passes with the backoff still running.
        assert!(
            tokio::time::timeout(Duration::from_millis(1), &mut waiting).await.is_err(),
            "the poll would ask again at once"
        );
        tokio::time::advance(Duration::from_millis(999)).await;
        waiting.await;
        assert_eq!(failures, 1);
    }

    #[test]
    fn waits_double_up_to_a_cap_and_telegram_s_wait_wins() {
        let waits: Vec<u64> = (0..7).map(|failures| backoff_wait(failures, None).as_secs()).collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 30, 30]);
        assert_eq!(backoff_wait(3, Some(Duration::from_secs(7))), Duration::from_secs(7));
    }

    #[test]
    fn only_a_refused_bot_ends_polling() {
        for (code, ends) in [(401, true), (404, true), (400, false), (420, false), (500, false)] {
            assert_eq!(fatal(&Error::Rpc(RpcError::new(code, "X", None))), ends, "{code}");
        }
        assert!(!fatal(&Error::Timeout));
    }

    #[test]
    fn a_webhook_ends_polling_but_another_poller_does_not() {
        let webhook =
            "CAN_T_USE_GETUPDATES_METHOD_WHILE_WEBHOOK_IS_ACTIVE_USE_DELETEWEBHOOK_TO_DELETE_THE_WEBHOOK_FIRST";
        assert!(fatal(&Error::Rpc(RpcError::new(409, webhook, None))));
        let poller = "TERMINATED_BY_OTHER_GETUPDATES_REQUEST_MAKE_SURE_THAT_ONLY_ONE_BOT_INSTANCE_IS_RUNNING";
        assert!(!fatal(&Error::Rpc(RpcError::new(409, poller, None))));
    }
}
