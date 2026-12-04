//! Session behaviour that only a paused clock reaches: the silence deadline that drops a link nobody answers.
//!
//! The clock is paused to jump the 75 s deadline and resumed before the reconnect dials, so `CONNECT_TIMEOUT` in
//! src/connection/mod.rs never sees a jumped clock, the trap the white-box tests in src/session/tests.rs note.

#[path = "support/fake_dc.rs"]
mod fake_dc;

use std::time::Duration;

use fake_dc::{FakeDc, Shared};
use tokio::sync::mpsc;
use vaegram::enums::ClientEvent;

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

// A silent server is dropped after `DEAD_AFTER` (75 s, src/session/mod.rs) and the connection comes back, which
// `Client::on_event` reports as `ClientEvent::Reconnected` (`Runner::reconnect`).
#[tokio::test]
async fn a_silent_server_is_declared_dead_and_reconnected() {
    let dc = FakeDc::start(Shared::default());
    let client = dc.client().await;
    let (tx, mut events) = mpsc::unbounded_channel();
    client.on_event(move |event| {
        let _ = tx.send(event);
    });
    wait_for("the first keepalive", || dc.shared.keepalives() >= 1).await;
    // Nothing comes back on this connection from here, so the link is silent whichever of the 60 s keepalive and
    // the 75 s deadline the jump below runs first.
    dc.shared.mute();

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(76)).await;
    // Back to real time before the reconnect dials, so the connect timeout isn't a jumped clock.
    tokio::time::resume();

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
    // The fake DC counts a connection once its own thread accepts it, which nothing orders with the event.
    wait_for("the second connection", || dc.shared.connections() == 2).await;
}
