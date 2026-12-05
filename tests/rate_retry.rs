//! The rate limiter and the retry policy, from outside the crate: what a call costs the client before it goes, and
//! what a failure goes through before the caller sees it.

use std::ops::ControlFlow;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use vaegram::raw::functions;
use vaegram::session::{AutoSleep, ChatRateLimits, RateCategory, RateLimits, RetryContext, RetryPolicy};
use vaegram::test::{Script, TestBuilder};
use vaegram::types::Upload;
use vaegram::{Client, Error, RpcError};

// A loopback data center over the real wire: the only public way to a client with a rate limiter is a connected one,
// since `RateLimiter::new` is crate-private.
#[allow(dead_code)]
#[path = "../benches/support/mockdc.rs"]
mod mockdc;

use mockdc::{AUTH_KEY, GROUP_ID, MockDc};
use vaegram::storage::{SessionData, session_string};

const SECOND: Duration = Duration::from_secs(1);

/// The FLOOD_WAIT Telegram answers a `wait`-second flood with.
fn flood(wait: u32) -> Error {
    Error::Rpc(RpcError::new(420, "FLOOD_WAIT", Some(wait)))
}

/// How many times the client sent `method`, retries included.
fn sends(script: &Script, method: &str) -> usize {
    script.calls().iter().filter(|call| call.method == method).count()
}

#[tokio::test(start_paused = true)]
async fn a_flood_wait_over_the_threshold_comes_back_intact() {
    let (client, script) = TestBuilder::new().auto_sleep(AutoSleep::new().threshold(2 * SECOND)).scripted();
    script.auto_reply(true);
    script.fail_next("messages.sendMessage", flood(5));

    let start = tokio::time::Instant::now();
    let error = client.send_message(42, "hi").await.unwrap_err();
    assert!(error.is("FLOOD_WAIT"), "{error}");
    assert_eq!(error.flood_wait(), Some(5 * SECOND), "the wait came back whole");
    assert_eq!(sends(&script, "messages.sendMessage"), 1, "a wait over the threshold isn't slept off");
    assert!(start.elapsed() < SECOND, "slept {:?} off a wait it hands over", start.elapsed());
}

#[tokio::test(start_paused = true)]
async fn tries_bound_the_flood_sleeps() {
    let (client, script) = TestBuilder::new().auto_sleep(AutoSleep::new().tries(2)).scripted();
    script.auto_reply(true);
    for _ in 0..3 {
        script.fail_next("messages.sendMessage", flood(1));
    }

    let start = tokio::time::Instant::now();
    let error = client.send_message(42, "hi").await.unwrap_err();
    assert!(error.is("FLOOD_WAIT"), "{error}");
    assert_eq!(error.flood_wait(), Some(SECOND));
    assert_eq!(sends(&script, "messages.sendMessage"), 3, "two sleeps, then the third wait came back");
    assert!(start.elapsed() >= 2 * SECOND, "slept {:?} for two waits", start.elapsed());
}

#[tokio::test(start_paused = true)]
async fn no_retries_sends_once_and_gives_a_file_part_no_retries_of_its_own() {
    // A test client never retries unless `auto_sleep` is set, so this one runs `NoRetries`.
    let (client, script) = TestBuilder::new().scripted();
    script.auto_reply(true);
    script.fail_next("messages.sendMessage", flood(30));
    let error = client.send_message(42, "hi").await.unwrap_err();
    assert!(error.is("FLOOD_WAIT"), "{error}");
    assert_eq!(sends(&script, "messages.sendMessage"), 1);

    // `NoRetries::retries_file_parts` is false, so a server error fails its part at once instead of going again on
    // its own.
    let (client, script) = TestBuilder::new().user(9, false).scripted();
    script.auto_reply(true);
    script.fail_next("upload.saveFilePart", RpcError::new(500, "INTERNAL", None));
    let error = client.upload_file(Upload::bytes("a.txt", b"hi")).await.unwrap_err();
    assert!(error.is("INTERNAL"), "{error}");
    assert_eq!(sends(&script, "upload.saveFilePart"), 1, "a file part kept its own retries under NoRetries");
}

#[tokio::test(start_paused = true)]
async fn a_file_part_gets_four_times_the_tries() {
    // One try sleeps off one FLOOD_WAIT for a request, and hands the next one over.
    let (client, script) = TestBuilder::new().auto_sleep(AutoSleep::new().tries(1)).scripted();
    script.auto_reply(true);
    for _ in 0..2 {
        script.fail_next("messages.sendMessage", flood(1));
    }
    let error = client.send_message(42, "hi").await.unwrap_err();
    assert!(error.is("FLOOD_WAIT"), "{error}");
    assert_eq!(sends(&script, "messages.sendMessage"), 2, "one sleep for a request");

    // The same policy gives one part of an upload four.
    let (client, script) = TestBuilder::new().user(9, false).auto_sleep(AutoSleep::new().tries(1)).scripted();
    script.auto_reply(true);
    for _ in 0..4 {
        script.fail_next("upload.saveFilePart", flood(1));
    }
    let file = client.upload_file(Upload::bytes("a.txt", b"hi")).await.unwrap();
    assert_eq!(file.name(), "a.txt");
    assert_eq!(sends(&script, "upload.saveFilePart"), 5, "four sleeps for a part, then the answer");
}

#[test]
fn a_category_is_read_from_the_method_name() {
    use RateCategory::{Account, Admin, Bulk, Media, Message, Query};
    for (name, category) in [
        ("messages.sendMessage", Message),
        ("messages.sendMedia", Media),
        ("photos.uploadProfilePhoto", Media),
        ("messages.editMessage", Message),
        ("messages.forwardMessages", Message),
        ("messages.getHistory", Query),
        ("channels.deleteMessages", Admin),
        ("channels.setStickers", Admin),
        ("messages.updatePinnedMessage", Admin),
        ("updates.getState", Bulk),
        ("updates.getDifference", Bulk),
        // `Ping` comes before `Pin`, so a ping isn't taken for a pin.
        ("ping", Bulk),
        ("account.updateProfile", Account),
        ("invokeWithLayer", Query),
    ] {
        assert_eq!(RateCategory::of(name), category, "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_send_takes_a_token_of_its_category_and_of_its_chat() {
    let mock = MockDc::start(Duration::ZERO);
    let limits = RateLimits::default()
        .limit(RateCategory::Message, 1.0, 1.0)
        .limit(RateCategory::Bulk, 1000.0, 1000.0)
        .limit(RateCategory::Global, 10.0, 20.0)
        .per_chat(ChatRateLimits::default());
    let client = Client::builder("mock-limits", 1, "mock")
        .session_string(mock.session_string())
        .rate_limits(limits)
        .connect()
        .await
        .unwrap();
    let limiter = client.rate_limiter().expect("the builder's limits reach the client");

    client.send_message(-GROUP_ID, "hi").await.unwrap();
    assert!(limiter.available(RateCategory::Message) < 1.0, "the send left no whole token of its category");
    // Read before the `try_acquire`s below, which take global tokens of their own.
    assert!(limiter.congestion() > 0.0, "the send took a token of the global bucket too");
    assert!(!limiter.try_acquire(RateCategory::Message), "a second send waits for a token");
    assert!(limiter.available(RateCategory::Bulk) >= 999.0, "another category kept its tokens");
    assert!(!limiter.try_acquire_chat(RateCategory::Bulk, -GROUP_ID), "the chat sent to has no token left");
    assert!(limiter.try_acquire_chat(RateCategory::Bulk, -GROUP_ID - 1), "another chat has its own bucket");
    assert_eq!(limiter.tracked_chats(), 2);

    // A limit a bucket can't work with is refused, as `ClientBuilder` refuses it when it connects.
    for (rate, burst) in [(0.0, 1.0), (f64::NAN, 1.0), (f64::INFINITY, 1.0), (1.0, 0.0)] {
        let error = limiter.update_limits(RateCategory::Message, rate, burst).unwrap_err();
        assert!(matches!(&error, Error::InvalidArgument(_)), "{rate}/{burst}: {error}");
    }
    limiter.update_limits(RateCategory::Message, 1.0, 1.0).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_send_waits_a_token_period() {
    let mock = MockDc::start(Duration::ZERO);
    let limits =
        RateLimits::default().limit(RateCategory::Message, 5.0, 1.0).limit(RateCategory::Global, 1000.0, 1000.0);
    let client = Client::builder("mock-pacing", 1, "mock")
        .session_string(mock.session_string())
        .rate_limits(limits)
        .connect()
        .await
        .unwrap();

    // One token a burst and five a second: the second token comes a fifth of a second after the first send took
    // its token, which is after `start`, so both sends together take at least that long.
    let start = std::time::Instant::now();
    client.send_message(-GROUP_ID, "one").await.unwrap();
    client.send_message(-GROUP_ID, "two").await.unwrap();
    assert!(start.elapsed() >= Duration::from_millis(190), "the two sends took {:?}", start.elapsed());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_user_account_gets_limits_without_asking() {
    let mock = MockDc::start(Duration::ZERO);
    let mut session = SessionData::new(2, AUTH_KEY);
    (session.addr, session.api_id, session.user_id, session.is_bot) = (Some(mock.addr), 1, 9, false);
    let client = Client::builder("mock-user", 1, "mock")
        .session_string(session_string::export(&session))
        .connect()
        .await
        .unwrap();

    // `RateLimits::user_account`: a message a second, five at once, and a limit for each chat.
    let limiter = client.rate_limiter().expect("a user account has limits without asking");
    let burst = limiter.available(RateCategory::Message);
    assert!(burst > 4.0 && burst <= 5.0, "a user account's message burst is {burst}, not the five of the docs");
    client.send_message(-GROUP_ID, "hi").await.unwrap();
    let after = limiter.available(RateCategory::Message);
    assert!(after < burst, "the send took no message token: {after} of {burst}");
    assert_eq!(limiter.tracked_chats(), 1, "the user account's limiter keeps its chats apart too");
}

/// What a policy was told about one failure.
#[derive(Clone, Debug, PartialEq)]
struct Seen {
    request: &'static str,
    fail_count: u32,
    flood_count: u32,
    slept_so_far: Duration,
    flood_wait: Option<Duration>,
    file_part: bool,
}

/// Records every failure it's asked about: sleeps 20 ms off the first, then hands the second over.
#[derive(Clone, Default)]
struct Watch(Arc<Mutex<Vec<Seen>>>);

impl RetryPolicy for Watch {
    fn should_retry(&self, ctx: &RetryContext<'_>) -> ControlFlow<(), Duration> {
        self.0.lock().unwrap().push(Seen {
            request: ctx.request,
            fail_count: ctx.fail_count,
            flood_count: ctx.flood_count,
            slept_so_far: ctx.slept_so_far,
            flood_wait: ctx.flood_wait,
            file_part: ctx.file_part,
        });
        if ctx.fail_count == 1 { ControlFlow::Continue(Duration::from_millis(20)) } else { ControlFlow::Break(()) }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_custom_policy_sees_each_failure_and_its_break_is_honoured() {
    let watch = Watch::default();
    let mock = MockDc::start(Duration::ZERO);
    let client = Client::builder("mock-policy", 1, "mock")
        .session_string(mock.session_string())
        .retry_policy(watch.clone())
        .connect()
        .await
        .unwrap();

    // The mock answers what it doesn't serve with a 400, so this fails each time it's sent.
    let start = std::time::Instant::now();
    let error = client.invoke(&functions::help::GetNearestDc {}).await.unwrap_err();
    assert!(start.elapsed() >= Duration::from_millis(20), "the first Continue's 20 ms weren't slept");
    assert!(matches!(&error, Error::Rpc(e) if e.code == 400 && e.name.starts_with("BENCH_UNSUPPORTED")), "{error}");
    assert_eq!(
        *watch.0.lock().unwrap(),
        [
            Seen {
                request: "help.getNearestDc",
                fail_count: 1,
                flood_count: 0,
                slept_so_far: Duration::ZERO,
                flood_wait: None,
                file_part: false,
            },
            Seen {
                request: "help.getNearestDc",
                fail_count: 2,
                flood_count: 0,
                slept_so_far: Duration::from_millis(20),
                flood_wait: None,
                file_part: false,
            },
        ],
        "asked once per failure, and told what the first Continue slept"
    );
}

/// Retries once at once, then hands the failure over.
#[derive(Clone, Default)]
struct Once(Arc<Mutex<usize>>);

impl RetryPolicy for Once {
    fn should_retry(&self, ctx: &RetryContext<'_>) -> ControlFlow<(), Duration> {
        *self.0.lock().unwrap() += 1;
        if ctx.fail_count == 1 { ControlFlow::Continue(Duration::ZERO) } else { ControlFlow::Break(()) }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retried_request_takes_one_token_not_two() {
    let once = Once::default();
    let mock = MockDc::start(Duration::ZERO);
    let limits = RateLimits::default().limit(RateCategory::Admin, 1.0, 3.0).limit(RateCategory::Global, 1000.0, 1000.0);
    let client = Client::builder("mock-retry-token", 1, "mock")
        .session_string(mock.session_string())
        .rate_limits(limits)
        .retry_policy(once.clone())
        .connect()
        .await
        .unwrap();
    let limiter = client.rate_limiter().unwrap();

    // A retry goes out below the limiter, so it takes no second token; the mock's 400 stands in for any failure a
    // policy retries. Not a request the client sends itself, so only this call touches `Admin`.
    let request = functions::messages::DeleteMessages { revoke: false, id: vec![1] };
    let before = limiter.available(RateCategory::Admin);
    let error = client.invoke(&request).await.unwrap_err();
    assert!(matches!(&error, Error::Rpc(_)), "{error}");
    assert_eq!(*once.0.lock().unwrap(), 2, "sent again once");
    let taken = before - limiter.available(RateCategory::Admin);
    assert!((taken - 1.0).abs() < 0.2, "two sends took {taken} tokens");
}
