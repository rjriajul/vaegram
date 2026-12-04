//! Gap recovery as a client sees it: updates pushed onto a running client's stream, the differences it asks Telegram
//! for, and the order the handlers get them in.
//!
//! Each test pushes hand-built TL updates with explicit `pts`/`pts_count`/`qts`/`seq`, because the kit's updates
//! number themselves from its own counters. A scripted client answers `updates.getState` with a fixed state, so the
//! difference a gap asks for can be read and answered exactly.

#![cfg(feature = "unstable-raw")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::task::JoinHandle;
use vaegram::raw::{Deserializable, Identifiable, Serializable, base, functions, types};
use vaegram::test::{RecordedCall, Reply, Script, TestUpdate};
use vaegram::utils::get_channel_id;
use vaegram::{Client, filters};

/// The date the scripted `updates.getState` hands the dispatcher.
const DATE: i32 = 1_700_000_000;

/// Runs `f` to its end while keeping the runtime busy, and gives up after 5 s of wall-clock time.
///
/// Each test pauses the clock once its first update is pushed and from then on waits only through this. A paused
/// clock jumps ahead on its own whenever the runtime has nothing to do, as while the dispatcher waits for the store's
/// own thread to save its state, and such a jump could pass the 500 ms a held update waits before its gap is given to
/// `updates.getDifference`. Yielding between polls never leaves the runtime idle, so the clock stays put however long
/// the box stalls, and a gap is given up only when a test advances the clock itself.
async fn spin<T>(f: impl Future<Output = T>) -> T {
    let start = std::time::Instant::now();
    let mut f = std::pin::pin!(f);
    while start.elapsed() < Duration::from_secs(5) {
        tokio::select! {
            biased;
            out = &mut f => return out,
            () = tokio::task::yield_now() => {}
        }
    }
    panic!("it hung");
}

/// The `pts`, `qts` and `date` of an `updates.getDifference` request, read from its TL bytes.
fn difference_request(call: &RecordedCall) -> (i32, i32, i32) {
    let body = call.body();
    let id = <functions::updates::GetDifference as Identifiable>::CONSTRUCTOR_ID.to_le_bytes();
    let at = body.windows(4).position(|window| window == id.as_slice()).expect("not an updates.getDifference");
    let mut buf = &body[at + 4..];
    let flags = u32::deserialize(&mut buf).unwrap();
    let pts = i32::deserialize(&mut buf).unwrap();
    for mask in [0b10, 0b1] {
        if flags & mask != 0 {
            let _ = i32::deserialize(&mut buf).unwrap();
        }
    }
    let date = i32::deserialize(&mut buf).unwrap();
    let qts = i32::deserialize(&mut buf).unwrap();
    (pts, qts, date)
}

/// A scripted `updates.getState`.
fn state(pts: i32, qts: i32) -> Reply {
    let state = types::updates::State { pts, qts, date: DATE, seq: 0, unread_count: 0 };
    Reply::Raw(base::updates::State::State(Box::new(state)).to_bytes())
}

/// An `updates.difference` page carrying `updates` and leaving the state at `pts`.
fn difference(updates: Vec<base::Update>, pts: i32) -> Reply {
    let state = types::updates::State { pts, qts: 0, date: DATE + 1, seq: 0, unread_count: 0 };
    let difference = types::updates::Difference {
        topics: None,
        new_messages: Vec::new(),
        new_encrypted_messages: Vec::new(),
        other_updates: updates,
        chats: Vec::new(),
        users: Vec::new(),
        state: base::updates::State::State(Box::new(state)),
    };
    Reply::Raw(base::updates::Difference::Difference(Box::new(difference)).to_bytes())
}

fn difference_too_long(pts: i32) -> Reply {
    let too_long = types::updates::DifferenceTooLong { pts };
    Reply::Raw(base::updates::Difference::DifferenceTooLong(too_long).to_bytes())
}

/// An `updates` packet of one update.
fn updates(update: base::Update, seq: i32) -> TestUpdate {
    let updates = types::Updates { updates: vec![update], users: Vec::new(), chats: Vec::new(), date: DATE, seq };
    TestUpdate::Raw(base::Updates::Updates(Box::new(updates)))
}

/// A deletion from the common message box, `pts_count` events past the state before it.
fn deleted(pts: i32, pts_count: i32) -> base::Update {
    let update = types::UpdateDeleteMessages { messages: vec![pts], pts, pts_count };
    base::Update::UpdateDeleteMessages(Box::new(update))
}

/// A deletion that moves no counter, so only the packet's `seq` numbers it.
fn plain(id: i32) -> base::Update {
    let update = types::UpdateDeleteMessages { messages: vec![id], pts: 0, pts_count: 0 };
    base::Update::UpdateDeleteMessages(Box::new(update))
}

/// A deletion from the channel `channel_id`'s own message box.
fn channel_deleted(channel_id: i64, pts: i32) -> base::Update {
    let update = types::UpdateDeleteChannelMessages { channel_id, messages: vec![pts], pts, pts_count: 1 };
    base::Update::UpdateDeleteChannelMessages(Box::new(update))
}

/// A `qts`-numbered update; its date names the `qts` so handlers can tell them apart.
fn stopped(qts: i32) -> base::Update {
    let update = types::UpdateBotStopped { user_id: 7, date: 1_000 + qts, stopped: true, qts };
    base::Update::UpdateBotStopped(Box::new(update))
}

/// Records what reaches `on_deleted_messages`: the chat (`None` for the common box) and the deleted id.
fn watch_deletes(client: &Client) -> UnboundedReceiver<(Option<i64>, i32)> {
    let (tx, rx) = unbounded_channel();
    client.on_deleted_messages(filters::all(), move |event| {
        let tx = tx.clone();
        async move {
            let chat = event.chat.map(|chat| chat.id);
            let _ = tx.send((chat, event.message_ids.first().copied().unwrap_or_default()));
            Ok(())
        }
    });
    rx
}

/// Records the date of what reaches `on_my_chat_member`.
fn watch_members(client: &Client) -> UnboundedReceiver<i32> {
    let (tx, rx) = unbounded_channel();
    client.on_my_chat_member(filters::all(), move |event| {
        let tx = tx.clone();
        let date = event.date;
        async move {
            let _ = tx.send(date);
            Ok(())
        }
    });
    rx
}

fn start(client: &Client) -> JoinHandle<vaegram::Result<()>> {
    let running = client.clone();
    tokio::spawn(async move { running.run().await })
}

async fn push(script: &Script, update: TestUpdate) {
    spin(script.push_stream(update)).await.unwrap();
}

/// Pushes a test's first update, then pauses the clock. The push runs on the real clock, since `push_stream` polls
/// on it until `run` has its state. The dispatcher only runs once this task yields, which is after the pause, so the
/// clock is paused before any update is held.
async fn push_first(script: &Script, update: TestUpdate) {
    push(script, update).await;
    tokio::time::pause();
}

async fn stop(client: &Client, run: JoinHandle<vaegram::Result<()>>) {
    client.stop();
    spin(run).await.unwrap().unwrap();
}

/// A `pts` hole holds what comes after it, fills in order, and drops a copy of an update already applied.
/// https://core.telegram.org/api/updates#pts-checking-and-applying
#[tokio::test]
async fn a_pts_gap_holds_an_update_until_the_missing_one_arrives() {
    let (client, script) = Client::scripted();
    script.auto_reply(true).on_call("updates.getState", |_| state(0, 0));
    let mut deletes = watch_deletes(&client);
    let run = start(&client);

    push_first(&script, updates(deleted(1, 1), 0)).await;
    assert_eq!(spin(deletes.recv()).await, Some((None, 1)));

    // The next one is past the hole at 2, so it is held; the missing one fills the hole, and both go out in `pts`
    // order, the missing one first.
    push(&script, updates(deleted(3, 1), 0)).await;
    push(&script, updates(deleted(2, 1), 0)).await;
    assert_eq!(spin(deletes.recv()).await, Some((None, 2)));
    assert_eq!(spin(deletes.recv()).await, Some((None, 3)));

    // A copy of one already applied is dropped unseen: the update after it is the next one a handler gets.
    push(&script, updates(deleted(3, 1), 0)).await;
    push(&script, updates(deleted(4, 1), 0)).await;
    assert_eq!(spin(deletes.recv()).await, Some((None, 4)));

    stop(&client, run).await;
}

/// A channel's `pts` is its own sequence: a hole there neither holds nor moves the account's common box.
/// https://core.telegram.org/api/updates#message-related-event-sequences
#[tokio::test]
async fn a_channel_gap_does_not_hold_the_account_box() {
    let (client, script) = Client::scripted();
    script.auto_reply(true).on_call("updates.getState", |_| state(0, 0));
    let mut deletes = watch_deletes(&client);
    let channel = get_channel_id(5);
    let run = start(&client);

    push_first(&script, updates(channel_deleted(5, 1), 0)).await;
    assert_eq!(spin(deletes.recv()).await, Some((Some(channel), 1)));

    // A hole in channel 5's pts holds the update after it, but not the common box, whose pts is still 0: the
    // account's update reaches a handler first.
    push(&script, updates(channel_deleted(5, 3), 0)).await;
    push(&script, updates(deleted(1, 1), 0)).await;
    assert_eq!(spin(deletes.recv()).await, Some((None, 1)));
    // Filling the channel's hole releases its updates in order, still apart from the account's.
    push(&script, updates(channel_deleted(5, 2), 0)).await;
    assert_eq!(spin(deletes.recv()).await, Some((Some(channel), 2)));
    assert_eq!(spin(deletes.recv()).await, Some((Some(channel), 3)));

    stop(&client, run).await;
}

/// A gap that is not filled within 500 ms is handed to `updates.getDifference` from the stored state, and what the
/// difference brings reaches the handlers while the held copy is dropped.
/// https://core.telegram.org/api/updates#recovering-gaps
#[tokio::test]
async fn a_gap_asks_for_the_difference_from_the_stored_state() {
    let (client, script) = Client::scripted();
    script.auto_reply(true).on_call("updates.getState", |_| state(0, 0));
    let asked = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&asked);
    script.on_call("updates.getDifference", move |call| {
        record.lock().unwrap().push(difference_request(call));
        difference(vec![deleted(1, 1)], 2)
    });
    let mut deletes = watch_deletes(&client);
    let run = start(&client);

    // pts 2 with the hole at 1 is held. An update no counter numbers goes out at once, and it comes after pts 2 on
    // the stream, so once a handler has it the dispatcher holds pts 2 and its 500 ms run from the paused clock.
    push_first(&script, updates(deleted(2, 1), 0)).await;
    push(&script, updates(plain(9), 0)).await;
    assert_eq!(spin(deletes.recv()).await, Some((None, 9)));
    // Past the 500 ms the gap is given up on. The difference covers pts 1 and 2; its own update reaches a handler...
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(spin(deletes.recv()).await, Some((None, 1)));
    // ...and the held copy of pts 2 does not come again: the update after it is the next one a handler gets.
    push(&script, updates(deleted(3, 1), 0)).await;
    assert_eq!(spin(deletes.recv()).await, Some((None, 3)));

    assert_eq!(*asked.lock().unwrap(), [(0, 0, DATE)], "one difference from the stored state");

    stop(&client, run).await;
}

/// `qts` is a second, independent sequence: its gap fills in order, and a copy is dropped.
/// https://core.telegram.org/api/updates#qts-secret-chats-bots
#[tokio::test]
async fn a_qts_gap_fills_in_order_and_drops_a_copy() {
    let (client, script) = Client::scripted();
    script.auto_reply(true).on_call("updates.getState", |_| state(0, 0));
    let mut members = watch_members(&client);
    let run = start(&client);

    // qts 3 is held until 1 and 2 fill the hole, so 1 is the first a handler gets.
    push_first(&script, updates(stopped(3), 0)).await;
    push(&script, updates(stopped(1), 0)).await;
    assert_eq!(spin(members.recv()).await, Some(1_001));
    push(&script, updates(stopped(2), 0)).await;
    assert_eq!(spin(members.recv()).await, Some(1_002));
    assert_eq!(spin(members.recv()).await, Some(1_003));

    // A copy is dropped: the update after it is the next one a handler gets.
    push(&script, updates(stopped(2), 0)).await;
    push(&script, updates(stopped(4), 0)).await;
    assert_eq!(spin(members.recv()).await, Some(1_004));

    stop(&client, run).await;
}

/// A `seq` hole holds the whole packet, the missing one applies it in order, and a packet whose `seq` was applied
/// is ignored.
/// https://core.telegram.org/api/updates#seq-checking-and-applying
#[tokio::test]
async fn a_seq_gap_holds_the_whole_packet_and_a_copy_is_ignored() {
    let (client, script) = Client::scripted();
    script.auto_reply(true).on_call("updates.getState", |_| state(0, 0));
    let mut deletes = watch_deletes(&client);
    let run = start(&client);

    // Seq 2 is held until seq 1 fills the hole, so 1 is the first a handler gets.
    push_first(&script, updates(plain(2), 2)).await;
    push(&script, updates(plain(1), 1)).await;
    assert_eq!(spin(deletes.recv()).await, Some((None, 1)));
    assert_eq!(spin(deletes.recv()).await, Some((None, 2)));

    // Seq 1 was applied: its copy carries nothing its own counter hasn't seen, so the packet after it is the next
    // one a handler gets.
    push(&script, updates(plain(1), 1)).await;
    push(&script, updates(plain(3), 3)).await;
    assert_eq!(spin(deletes.recv()).await, Some((None, 3)));

    stop(&client, run).await;
}

/// `updatesTooLong` resyncs from the state the server names: the difference is asked again from it, and what it
/// brings reaches the handlers.
/// https://core.telegram.org/api/updates#recovering-gaps
#[tokio::test]
async fn updates_too_long_resyncs_from_the_state_the_server_names() {
    let (client, script) = Client::scripted();
    script.auto_reply(true).on_call("updates.getState", |_| state(0, 0));
    let asked = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&asked);
    script.on_call("updates.getDifference", move |call| {
        let (pts, _, _) = difference_request(call);
        record.lock().unwrap().push(pts);
        if pts == 0 { difference_too_long(50) } else { difference(vec![deleted(50, 1)], 51) }
    });
    let mut deletes = watch_deletes(&client);
    let run = start(&client);

    push_first(&script, TestUpdate::Raw(base::Updates::UpdatesTooLong)).await;
    assert_eq!(spin(deletes.recv()).await, Some((None, 50)));

    assert_eq!(*asked.lock().unwrap(), [0, 50], "asked again from the pts the server gave");

    stop(&client, run).await;
}
