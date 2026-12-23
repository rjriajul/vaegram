//! The `getUpdates` long poll that feeds the dispatcher of a client in Bot API mode while it runs, and the queueing
//! of one update it shares with the webhook receiver.

use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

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

/// The poll one `run` drives; dropping it stops the poll.
pub(crate) struct Polling {
    task: JoinHandle<()>,
    transport: Arc<Transport>,
}

impl Polling {
    /// What ended the poll for good, which `run` ends with; `None` while it polls, or when `stop` ended it.
    pub(crate) fn failure(&self) -> Option<Error> {
        self.transport.failed.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

impl Drop for Polling {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Starts polling for a client in Bot API mode, until `stop`; `None` for any other client, and for a run a webhook
/// feeds ([`Webhook::run`](super::Webhook::run)). A poll Telegram refuses for good leaves its error for
/// [`Polling::failure`] and stops the client, so `run` ends once the handlers already running are done, as after a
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
    Some(Polling { task, transport })
}

async fn stopped(mut stop: watch::Receiver<bool>) {
    drop(stop.wait_for(|stopped| *stopped).await);
}

/// Polls until the dispatcher is gone, `None`, or Telegram refuses the bot for good, with that error. Without
/// catch-up, the first poll of a client asks for the newest update alone, which confirms every older one to
/// Telegram, and skips it too, as an MTProto bot starting without catch-up does.
async fn take_updates(transport: &Transport, catch_up: bool) -> Option<Error> {
    let fresh = transport.offset.load(Ordering::Acquire) == 0 && transport.handed.load(Ordering::Acquire) == 0;
    let mut skip = !catch_up && fresh;
    let mut failures = 0u32;
    let mut last_conflict = None;
    loop {
        // A poll confirms to Telegram every update below its offset, so it first waits until the dispatcher took
        // every queued update. One still queued when `run` stops is taken by the next `run`, and confirmed then.
        if !drained(transport).await {
            return None;
        }
        transport.offset.fetch_max(transport.handed.load(Ordering::Acquire), Ordering::AcqRel);
        let (body, hold) = if skip {
            (json!({ "offset": -1, "limit": 1, "timeout": 0 }), Duration::ZERO)
        } else {
            let offset = transport.offset.load(Ordering::Acquire);
            (json!({ "offset": offset, "timeout": POLL_WAIT.as_secs(), "allowed_updates": ALLOWED }), POLL_WAIT)
        };
        let updates = match transport.api.call_holding("getUpdates", &body, hold).await {
            Ok(Value::Array(updates)) => updates,
            Ok(_) => {
                backoff(&mut failures, None).await;
                continue;
            }
            Err(error) if fatal(&error) => return Some(error),
            Err(error) => {
                let flood_wait = error.flood_wait();
                if new_conflict(&error, &mut last_conflict) {
                    transport.events.warn(ClientEvent::DifferenceFailed { error: Arc::new(error) });
                }
                backoff(&mut failures, flood_wait).await;
                continue;
            }
        };
        if skip {
            skip = false;
            failures = 0;
            if let Some(last) = updates.last().and_then(update_id) {
                transport.handed.fetch_max(last.saturating_add(1), Ordering::AcqRel);
            }
            continue;
        }
        let handed = transport.handed.load(Ordering::Acquire);
        let count = updates.len();
        for value in updates {
            if !hand_on(transport, value).await {
                return None;
            }
        }
        // A reply whose updates couldn't move the offset (`update_id` missing, say) would be asked for again at
        // once, with the same offset, for ever: it counts as a failed poll and waits as one does. An empty reply is
        // the long poll's own wait and asks again at once.
        if !progressed(handed, transport.handed.load(Ordering::Acquire), count) {
            backoff(&mut failures, None).await;
            continue;
        }
        failures = 0;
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

fn update_id(value: &Value) -> Option<i64> {
    value.get("update_id")?.as_i64()
}

/// Queues one update for the dispatcher and counts it as handed on; `false` once the dispatcher is gone. An update
/// of a kind the bridge doesn't map, or one that doesn't parse, is confirmed with the others all the same; one
/// without its id can't be confirmed, so it is reported and skipped.
async fn hand_on(transport: &Transport, value: Value) -> bool {
    let Some(id) = update_id(&value) else {
        // Without its id the update can't be confirmed to Telegram, so it can only be dropped; say so, as with a
        // Bot API update that doesn't parse.
        transport.events.emit(ClientEvent::UpdateParseFailed { constructor_id: 0, len: value.to_string().len() });
        return true;
    };
    if !queue(transport, value).await {
        return false;
    }
    // Nothing awaited since the send in `queue`, so a poll aborted around here never queues an update it doesn't
    // count.
    transport.handed.fetch_max(id.saturating_add(1), Ordering::AcqRel);
    true
}

/// Queues one update for the dispatcher, as an MTProto connection would push it; `false` once the dispatcher is
/// gone. An update of a kind the bridge doesn't map, or one that doesn't parse, is dropped and `true`. The send is
/// the last thing awaited, so a caller that cancels this future never has the update queued.
pub(super) async fn queue(transport: &Transport, value: Value) -> bool {
    let mut peers = Peers::new(transport.me());
    let parsed = match <bot::Update as serde::Deserialize>::deserialize(&value) {
        Ok(update) => Some(update),
        Err(_) => {
            // The Bot API sent an update this client can't read: report it as an update that fails to deserialize
            // over MTProto is reported, instead of losing it silently. JSON has no TL constructor id.
            transport.events.emit(ClientEvent::UpdateParseFailed { constructor_id: 0, len: value.to_string().len() });
            None
        }
    };
    let carried = parsed.as_ref().and_then(|u| {
        let message = u.message.as_deref().or(u.edited_message.as_deref());
        message.or(u.channel_post.as_deref()).or(u.edited_channel_post.as_deref())
    });
    // Kept before the update is queued, so the message the dispatcher builds finds the message it replies to.
    if let Some(message) = carried {
        transport.carry(message);
    }
    if let Some(query) = parsed.as_ref().and_then(|u| u.callback_query.as_ref()) {
        transport.press(query);
    }
    let Some(update) = parsed.and_then(|u| convert::update(u, &mut peers)) else {
        return true;
    };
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
    transport.updates.send(incoming).await.is_ok()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::json;
    use tokio::sync::mpsc;

    use super::{
        CONFLICT_QUIET, Transport, backoff, backoff_wait, fatal, hand_on, new_conflict, progressed, queue, take_updates,
    };
    use crate::bot_api::BotApi;
    use crate::bot_api::test_api::TestApi;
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

        assert!(queue(&transport, missing).await);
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

        assert!(hand_on(&transport, nameless).await);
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
