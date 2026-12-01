//! Update-gap contracts, each asserted against the contract the client previously didn't meet.
//!
//! `updates.getState` is scripted with a fixed state, and each pushed packet names its own date, so the difference a
//! gap asks for can be read exactly.

#![cfg(feature = "unstable-raw")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc::UnboundedReceiver;
use vaegram::raw::{Deserializable, Identifiable, Serializable, base, functions, types};
use vaegram::test::{RecordedCall, Reply, TestUpdate};
use vaegram::{Client, filters};

/// The date the scripted `updates.getState` hands the dispatcher.
const DATE: i32 = 1_700_000_000;

async fn soon<T>(f: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), f).await.expect("it hung")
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

fn state(pts: i32, qts: i32) -> Reply {
    let state = types::updates::State { pts, qts, date: DATE, seq: 0, unread_count: 0 };
    Reply::Raw(base::updates::State::State(Box::new(state)).to_bytes())
}

/// The stale `updates.differenceEmpty`.
fn difference_empty() -> Reply {
    let empty = types::updates::DifferenceEmpty { date: DATE, seq: 0 };
    Reply::Raw(base::updates::Difference::DifferenceEmpty(empty).to_bytes())
}

fn updates(update: base::Update, seq: i32, date: i32) -> TestUpdate {
    let updates = types::Updates { updates: vec![update], users: Vec::new(), chats: Vec::new(), date, seq };
    TestUpdate::Raw(base::Updates::Updates(Box::new(updates)))
}

fn deleted(pts: i32, pts_count: i32) -> base::Update {
    let update = types::UpdateDeleteMessages { messages: vec![pts], pts, pts_count };
    base::Update::UpdateDeleteMessages(Box::new(update))
}

fn watch_deletes(client: &Client) -> UnboundedReceiver<i32> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    client.on_deleted_messages(filters::all(), move |event| {
        let tx = tx.clone();
        let id = event.message_ids.first().copied().unwrap_or_default();
        async move {
            let _ = tx.send(id);
            Ok(())
        }
    });
    rx
}

/// An `updates` packet applied with `seq_start == 0` moves the stored `date`, as
/// https://core.telegram.org/api/updates#seq-checking-and-applying says: "If seq_start === 0, the updates can be
/// applied", and an applied packet updates the state with "date from the constructor". The rule is on the packet,
/// not on each of its updates: the second packet's delete is held for a pts gap, but its date still moves the state,
/// so the difference the gap is given to asks from `DATE + 101`.
#[tokio::test]
async fn an_applied_packet_moves_the_stored_date() {
    let (client, script) = Client::scripted();
    script.auto_reply(true).on_call("updates.getState", |_| state(0, 0));
    let asked = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&asked);
    script.on_call("updates.getDifference", move |call| {
        record.lock().unwrap().push(difference_request(call));
        difference_empty()
    });
    let mut deletes = watch_deletes(&client);
    let running = client.clone();
    let run = tokio::spawn(async move { running.run().await });

    // A packet dated DATE + 100 moves pts to 1.
    soon(script.push_stream(updates(deleted(1, 1), 0, DATE + 100))).await.unwrap();
    assert_eq!(soon(deletes.recv()).await, Some(1));

    // A hole at 2 is given to the difference after 500 ms, which then delivers the held pts 3.
    soon(script.push_stream(updates(deleted(3, 1), 0, DATE + 101))).await.unwrap();
    assert_eq!(soon(deletes.recv()).await, Some(3));

    let requests = asked.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "one difference: {requests:?}");
    assert_eq!(requests[0].2, DATE + 101, "the difference asks from the last packet's date");

    client.stop();
    soon(run).await.unwrap().unwrap();
}
