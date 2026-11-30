//! A server that repeats a non-final difference page must not make the client loop for ever. The spec paginates
//! "until a `final`/non-slice result is returned" and gives no bound (https://core.telegram.org/api/updates), so the
//! client has to notice a page that makes no progress itself and give the gap up instead of asking again.

#![cfg(feature = "unstable-raw")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use vaegram::Client;
use vaegram::raw::{Deserializable, Identifiable, Serializable, base, functions, types};
use vaegram::test::{RecordedCall, Reply, TestUpdate};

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

/// The state a run starts from: nothing read yet, at the scripted date.
fn state() -> Reply {
    let state = types::updates::State { pts: 0, qts: 0, date: DATE, seq: 0, unread_count: 0 };
    Reply::Raw(base::updates::State::State(Box::new(state)).to_bytes())
}

/// A non-final page that carries nothing and leaves the state where the request began.
fn repeated_page() -> Reply {
    let state = types::updates::State { pts: 0, qts: 0, date: DATE, seq: 0, unread_count: 0 };
    let slice = types::updates::DifferenceSlice {
        topics: None,
        new_messages: Vec::new(),
        new_encrypted_messages: Vec::new(),
        other_updates: Vec::new(),
        chats: Vec::new(),
        users: Vec::new(),
        intermediate_state: base::updates::State::State(Box::new(state)),
    };
    Reply::Raw(base::updates::Difference::DifferenceSlice(Box::new(slice)).to_bytes())
}

fn updates(update: base::Update, seq: i32, date: i32) -> TestUpdate {
    let updates = types::Updates { updates: vec![update], users: Vec::new(), chats: Vec::new(), date, seq };
    TestUpdate::Raw(base::Updates::Updates(Box::new(updates)))
}

fn deleted(pts: i32, pts_count: i32) -> base::Update {
    let update = types::UpdateDeleteMessages { messages: vec![pts], pts, pts_count };
    base::Update::UpdateDeleteMessages(Box::new(update))
}

/// A difference page that names the state the request began from, again and again, is a server that makes no
/// progress: the client asks once, then gives the gap up and delivers what it holds instead of paginating without
/// end.
#[tokio::test]
async fn a_repeated_non_final_page_is_given_up_instead_of_looped() {
    let (client, script) = Client::scripted();
    script.auto_reply(true).on_call("updates.getState", |_| state());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&asked);
    script.on_call("updates.getDifference", move |call| {
        let mut asked = record.lock().unwrap();
        // Ten is enough to tell a loop (thousands) from the one request a give-up makes.
        if asked.len() < 10 {
            asked.push(difference_request(call));
        }
        repeated_page()
    });
    let running = client.clone();
    let run = tokio::spawn(async move { running.run().await });

    // A hole at pts 2: an update numbered 3 over the stored pts 0 is held for the gap timer.
    soon(script.push_stream(updates(deleted(3, 1), 0, DATE + 1))).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;

    let requests = asked.lock().unwrap().clone();
    assert!(!requests.is_empty(), "the gap asked for no difference");
    assert!(requests.len() <= 3, "the difference looped: {} requests", requests.len());
    assert!(requests.iter().all(|&(pts, _, _)| pts == 0), "a request asked from a moved state: {requests:?}");

    client.stop();
    soon(run).await.unwrap().unwrap();
}
