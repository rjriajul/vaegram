//! The session as a client sees it: a link that drops with a request in flight, a restart, a keepalive after a
//! minute of silence, a transport error 404 and an update queue that overflows.
//!
//! Every test talks to a fake DC on loopback that speaks the real wire, so what the session does after a connection
//! ends is observed from outside: which messages it sent, and what `invoke` returned.

#[path = "support/fake_dc.rs"]
mod fake_dc;

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use fake_dc::{FakeDc, Shared};
use tokio::sync::mpsc;
use vaegram::enums::ClientEvent;
use vaegram::raw::{base, functions};
use vaegram::{Error, filters};

/// Waits for `done` in real time, up to 10 s of wall-clock time; a test that never sees it fails instead of hanging.
async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("timed out waiting for {what}");
}

/// Waits for `done` on a paused clock: yielding keeps the runtime busy, so time doesn't jump ahead on its own. It
/// gives up after 10 s of wall-clock time.
async fn spin_for(what: &str, mut done: impl FnMut() -> bool) {
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        if done() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("timed out waiting for {what}");
}

// `Client::restart` promises that "waiting requests are checked and sent again"; the check asks the server which
// msg_ids it got, so a request it has is never run twice (`Runner::resend_pending` in src/session/mod.rs).
#[tokio::test]
async fn a_request_the_server_got_is_not_sent_again_after_a_reconnect() {
    let dc = FakeDc::start(Shared::default());
    dc.shared.hold_ping.store(true, Ordering::Release);
    let client = dc.client().await;

    let call = tokio::spawn({
        let client = client.clone();
        async move { client.invoke(&functions::Ping { ping_id: 7 }).await }
    });
    wait_for("the server to take the ping", || dc.shared.pings() == 1).await;
    client.restart().unwrap();

    let answer = tokio::time::timeout(Duration::from_secs(10), call).await.expect("the call didn't end").unwrap();
    let base::Pong::Pong(pong) = answer.unwrap();
    // One copy went out; the server had it, so the client asked and waited instead of sending it again.
    assert_eq!((pong.ping_id, dc.shared.connections(), dc.shared.pings()), (7, 2, 1));
    assert!(dc.shared.state_reqs() >= 1, "the client didn't check what the server had");
}

// A request the server never took is re-sent once after the reconnect: a lost link must not lose a call, and the
// resend must not go out twice (`Runner::resend_pending`).
#[tokio::test]
async fn a_request_lost_with_the_link_goes_again_once_after_the_reconnect() {
    let dc = FakeDc::start(Shared::default());
    dc.shared.drop_ping.store(true, Ordering::Release);
    let client = dc.client().await;

    let answer = tokio::time::timeout(Duration::from_secs(10), client.invoke(&functions::Ping { ping_id: 11 }))
        .await
        .expect("the call didn't end")
        .unwrap();
    let base::Pong::Pong(pong) = answer;
    // Two copies went out: the one the dropped link never took, and the one the reconnect sent again.
    assert_eq!((pong.ping_id, dc.shared.connections(), dc.shared.pings()), (11, 2, 2));
    assert_eq!(dc.shared.state_reqs(), 1);
}

// `ClientEvent::Reconnected` says "updates missed meanwhile are being fetched": a reconnect pushes an
// `UpdatesTooLong` for the dispatcher (`Runner::request_difference`), which asks for a difference.
#[tokio::test]
async fn a_reconnect_fetches_the_difference_and_keeps_the_updates_flowing() {
    let shared = Shared::default();
    shared.push_on_difference.store(1, Ordering::Release);
    let dc = FakeDc::start(shared);
    let client = dc.client().await;

    let handled = Arc::new(AtomicU32::new(0));
    let count = handled.clone();
    client.on_message(filters::all(), move |message| {
        assert_eq!(message.text(), "after");
        count.fetch_add(1, Ordering::Relaxed);
        async { Ok(()) }
    });
    let (tx, mut events) = mpsc::unbounded_channel();
    client.on_event(move |event| {
        let _ = tx.send(event);
    });
    let runner = tokio::spawn({
        let client = client.clone();
        async move { client.run().await }
    });
    wait_for("the dispatcher to start", || dc.shared.states() >= 1).await;
    let diffs = dc.shared.differences();

    client.restart().unwrap();

    let reconnected = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = events.recv().await {
            if matches!(event, ClientEvent::Reconnected { .. }) {
                return event;
            }
        }
        panic!("the event stream ended");
    })
    .await
    .expect("no reconnect event");
    assert!(matches!(reconnected, ClientEvent::Reconnected { dc: 2, attempt: 1, .. }), "{reconnected:?}");

    wait_for("a difference fetch after the reconnect", || dc.shared.differences() > diffs).await;
    wait_for("the update pushed with the difference", || handled.load(Ordering::Relaxed) >= 1).await;
    assert_eq!(handled.load(Ordering::Relaxed), 1);
    assert!(client.is_connected());
    runner.abort();
}

// The session "pings" a silent server every 60 s (`PING_EVERY` in src/session/mod.rs) and keeps the link while the
// silence is under `DEAD_AFTER` (75 s). The first tick of an interval is ready at once, so the connection sends
// one keepalive with it; the next one is the 60 s mark.
#[tokio::test]
async fn a_keepalive_goes_out_after_a_minute_of_silence() {
    let dc = FakeDc::start(Shared::default());
    let client = dc.client().await;
    wait_for("the first keepalive", || dc.shared.keepalives() >= 1).await;
    // Paused only now: a paused clock jumps past the connect timeout while a real socket is still connecting.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(50)).await;
    // Let the runner act on every timer that came due, so a keepalive it owed is written before the ping below.
    for _ in 0..1_000 {
        tokio::task::yield_now().await;
    }
    // A barrier on the same connection: the server handles its packets in order and answers the ping only once it
    // has handled the packet carrying it, so a keepalive written before the ping has been counted by then. The clock
    // stays at 50 s meanwhile (spinning keeps it from jumping), so no tick sees the waiting ping as silence.
    let ping = tokio::spawn({
        let client = client.clone();
        async move { client.invoke(&functions::Ping { ping_id: 3 }).await }
    });
    spin_for("the ping's answer", || ping.is_finished()).await;
    let base::Pong::Pong(pong) = ping.await.unwrap().unwrap();
    assert_eq!(pong.ping_id, 3);
    assert_eq!(dc.shared.keepalives(), 1, "a keepalive went out before the 60 s mark");
    tokio::time::advance(Duration::from_secs(11)).await;
    spin_for("the keepalive at the 60 s mark", || dc.shared.keepalives() >= 2).await;
    assert!(client.is_connected(), "61 s of silence under the 75 s deadline dropped the link");
}

// Transport error 404 is the server saying the auth key isn't there: the error tells the user to delete the session
// file, so the session ends rather than reconnecting (`Runner::ends_session` in src/session/pfs.rs).
#[tokio::test]
async fn a_transport_404_ends_the_session_instead_of_reconnecting() {
    let dc = FakeDc::start(Shared::default());
    dc.shared.refuse.store(true, Ordering::Release);
    let client = dc.client().await;

    let Err(error) = client.invoke(&functions::Ping { ping_id: 1 }).await else { panic!("the call went through") };
    assert!(matches!(error, Error::Transport(404)), "{error:?}");
    assert_eq!(error.to_string(), "transport error 404: auth key not found; delete the session file");
    assert!(!client.is_connected());
    let Err(next) = client.invoke(&functions::Ping { ping_id: 2 }).await else { panic!("the session took a call") };
    assert!(matches!(next, Error::Transport(404)), "{next:?}");
    assert_eq!(dc.shared.connections(), 1, "the client reconnected on a refused key");
}

// The update queue holds `updates_capacity` batches; past that, "batches are dropped and an `UpdatesTooLong` stands
// in for them", coming back "after `ClientEvent::UpdatesDropped` fires" (the `UpdatesRx` docs).
#[tokio::test]
async fn updates_past_the_queue_come_back_as_one_too_long() {
    let shared = Shared::default();
    shared.push_on_me.store(3, Ordering::Release);
    let dc = FakeDc::start(shared);
    let client = dc.builder().updates_capacity(1).connect().await.unwrap();
    let (tx, mut events) = mpsc::unbounded_channel();
    client.on_event(move |event| {
        let _ = tx.send(event);
    });

    let runner = tokio::spawn({
        let client = client.clone();
        async move { client.run().await }
    });
    let dropped = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = events.recv().await {
            if let ClientEvent::UpdatesDropped { count, unrecoverable, .. } = event {
                return (count, unrecoverable);
            }
        }
        panic!("the event stream ended");
    })
    .await
    .expect("no dropped-updates event");

    // Three batches pushed while nothing was reading, one slot: two were dropped, and each held an update that moves
    // pts, which a difference brings back.
    assert_eq!(dropped, (2, 0));
    wait_for("the difference asked for the dropped batches", || dc.shared.differences() >= 1).await;
    runner.abort();
}
