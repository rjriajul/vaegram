//! Phone calls with both sides offline: two test clients, and the test in Telegram's place between them.
#![cfg(feature = "plugins")]
// The test kit takes phone call updates and the answers to `phone.*` as TL only.
#![cfg(feature = "unstable-raw")]

use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Waker};
use std::time::Duration;

use sha1::Sha1;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio::time::Instant;
use vaegram::enums::PhoneCallDiscardReason;
use vaegram::plugins::{Call, CallConnection, CallEnd, CallEvent, CallReady, CallState, Calls, CallsHandle};
use vaegram::raw::{Deserializable, Serializable, base, types};
use vaegram::session::AutoSleep;
use vaegram::test::{RecordedCall, Reply, Script, TestBuilder, TestMessage, TestUpdate, TestUser};
use vaegram::{Client, Error, RpcError, filters};

use base::PhoneCallDiscardReason as Reason;

const ALICE: i64 = 1;
const BOB: i64 = 2;
const CALL: i64 = 77;

/// The prime Telegram's `messages.getDhConfig` sends.
const PRIME: &str = concat!(
    "C71CAEB9C6B1C9048E6C522F70F13F73980D40238E3E21C14934D037563D930F",
    "48198A0AA7C14058229493D22530F4DBFA336F6E0AC925139543AED44CCE7C37",
    "20FD51F69458705AC68CD4FE6B6B13ABDC9746512969328454F18FAF8C595F64",
    "2477FE96BB2A941D5BCD1D4AC8CC49880708FA9B378E3C4F3A9060BEE67CF9A4",
    "A4A695811051907E162753B56B0F6B410DBA74D8A84B2A14B3144E0EF1284754",
    "FD17ED950D5965B4B9DD46582DB1178D169C6BC465B0D6FF9CA3928FEF5B9AE4",
    "E418FC15E83EBEA0F87FA9FF5EED70050DED2849F47BF959D956850CE929851F",
    "0D8115F635B105EE2E4E15D04B2454BF6F4FADF034B10403119CD8E3B92FCC5B",
);

fn prime() -> Vec<u8> {
    (0..PRIME.len()).step_by(2).map(|i| u8::from_str_radix(&PRIME[i..i + 2], 16).unwrap()).collect()
}

/// Fails instead of hanging when what the test waits for never comes.
async fn soon<T>(f: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(120), f).await.expect("it never came")
}

/// One user's client with the plugin, and the calls its `on_incoming` got.
struct Side {
    client: Client,
    script: Script,
    calls: CallsHandle,
    incoming: mpsc::UnboundedReceiver<Call>,
}

/// The user `id`, whom Telegram sends `g` and `p` for the key.
fn side(id: i64, g: i32, p: Vec<u8>) -> Side {
    let (ring, incoming) = mpsc::unbounded_channel();
    let plugin = Calls::new().library_versions(["9.0.0"]).on_incoming(move |call| {
        let _ = ring.send(call);
        async { Ok(()) }
    });
    side_with(TestBuilder::new().user(id, false), g, p, plugin, incoming)
}

fn side_with(builder: TestBuilder, g: i32, p: Vec<u8>, plugin: Calls, incoming: mpsc::UnboundedReceiver<Call>) -> Side {
    let (client, script) = builder.scripted();
    script.auto_reply(true);
    let config = types::messages::DhConfig { g, p, version: 1, random: Vec::new() };
    let config = base::messages::DhConfig::DhConfig(Box::new(config)).to_bytes();
    script.on_call("messages.getDhConfig", move |_| Reply::Raw(config.clone()));
    script.on_call("phone.requestCall", |_| phone_call(waiting(false)));
    script.on_call("phone.acceptCall", |_| phone_call(waiting(false)));
    script.on_call("phone.confirmCall", |call| {
        let (g_a, fingerprint) = confirmation(call);
        phone_call(confirmed(g_a, fingerprint))
    });
    script.on_call("phone.receivedCall", |_| Reply::Bool(true));
    script.on_call("phone.sendSignalingData", |_| Reply::Bool(true));
    script.on_call("phone.discardCall", |_| {
        let none = types::Updates { updates: Vec::new(), users: Vec::new(), chats: Vec::new(), date: 1, seq: 0 };
        Reply::Raw(base::Updates::Updates(Box::new(none)).to_bytes())
    });
    // Known from the start: looking him up in the storage's thread would let a paused clock run on.
    script.know_user(TestUser::new(BOB));

    let calls = plugin.handle();
    client.plugin(plugin).unwrap();
    Side { client, script, calls, incoming }
}

fn user(id: i64) -> Side {
    side(id, 3, prime())
}

/// Alice with a client that sleeps off FLOOD_WAITs, which is how a request here takes its time.
fn patient_alice() -> Side {
    let builder = TestBuilder::new().user(ALICE, false).auto_sleep(AutoSleep::new());
    side_with(builder, 3, prime(), Calls::new(), mpsc::unbounded_channel().1)
}

fn flood_wait(seconds: u32) -> RpcError {
    RpcError::new(420, "FLOOD_WAIT", Some(seconds))
}

impl Side {
    /// Telegram's `updatePhoneCall`.
    async fn tell(&self, call: base::PhoneCall) {
        self.script.feed(TestUpdate::Raw(update(call))).await;
    }

    async fn signal(&self, data: &[u8]) {
        let update = types::UpdatePhoneCallSignalingData { phone_call_id: CALL, data: data.to_vec() };
        let update = base::Update::UpdatePhoneCallSignalingData(Box::new(update));
        self.script.feed(TestUpdate::Raw(short(update))).await;
    }

    /// The next `method` request, past the others before it.
    async fn request(&self, method: &str) -> RecordedCall {
        loop {
            let call = soon(self.script.recv()).await.unwrap();
            if call.method == method {
                return call;
            }
        }
    }

    /// Why this side told Telegram the call is over.
    async fn discarded(&self) -> Reason {
        let call = self.request("phone.discardCall").await;
        let buf = &mut &call.body()[4..];
        next::<u32>(buf);
        next::<base::InputPhoneCall>(buf);
        next::<i32>(buf);
        next(buf)
    }

    fn sent(&self, method: &str) -> usize {
        self.script.calls().iter().filter(|call| call.method == method).count()
    }

    /// A call to this side comes in from Alice, who committed to `g_a_hash`.
    async fn ring(&mut self, id: i64, g_a_hash: Vec<u8>) -> Call {
        self.tell(requested(id, g_a_hash)).await;
        soon(self.incoming.recv()).await.unwrap()
    }
}

/// Hands an update over from inside a responder, before its answer goes out: `dispatch` never waits, so one poll does.
fn overtake(script: &Script, call: base::PhoneCall) {
    let told = pin!(script.dispatch(TestUpdate::Raw(update(call))));
    assert!(told.poll(&mut Context::from_waker(Waker::noop())).is_ready());
}

/// Lets the tasks a test started go on for a while.
async fn turns(n: usize) {
    for _ in 0..n {
        tokio::task::yield_now().await;
    }
}

fn next<T: Deserializable>(buf: &mut &[u8]) -> T {
    T::deserialize(buf).unwrap()
}

/// The `g_a_hash` of a `phone.requestCall`.
fn commitment(call: &RecordedCall) -> Vec<u8> {
    let buf = &mut &call.body()[4..];
    next::<u32>(buf);
    next::<base::InputUser>(buf);
    next::<i32>(buf);
    next(buf)
}

/// The `g_b` of a `phone.acceptCall`, or the data of a `phone.sendSignalingData`.
fn payload(call: &RecordedCall) -> Vec<u8> {
    let buf = &mut &call.body()[4..];
    next::<base::InputPhoneCall>(buf);
    next(buf)
}

/// The `g_a` and the key fingerprint of a `phone.confirmCall`.
fn confirmation(call: &RecordedCall) -> (Vec<u8>, i64) {
    let buf = &mut &call.body()[4..];
    next::<base::InputPhoneCall>(buf);
    (next(buf), next(buf))
}

fn short(update: base::Update) -> base::Updates {
    base::Updates::UpdateShort(Box::new(types::UpdateShort { update, date: 0 }))
}

fn update(phone_call: base::PhoneCall) -> base::Updates {
    short(base::Update::UpdatePhoneCall(Box::new(types::UpdatePhoneCall { phone_call })))
}

fn phone_call(phone_call: base::PhoneCall) -> Reply {
    let answer = types::phone::PhoneCall { phone_call, users: Vec::new() };
    Reply::Raw(base::phone::PhoneCall::PhoneCall(Box::new(answer)).to_bytes())
}

fn protocol() -> base::PhoneCallProtocol {
    base::PhoneCallProtocol::PhoneCallProtocol(Box::new(types::PhoneCallProtocol {
        udp_p2p: true,
        udp_reflector: true,
        min_layer: 65,
        max_layer: 92,
        library_versions: vec!["9.0.0".into()],
    }))
}

fn waiting(ringing: bool) -> base::PhoneCall {
    base::PhoneCall::PhoneCallWaiting(Box::new(types::PhoneCallWaiting {
        video: false,
        id: CALL,
        access_hash: 5,
        date: 1,
        admin_id: ALICE,
        participant_id: BOB,
        protocol: protocol(),
        receive_date: ringing.then_some(2),
    }))
}

fn requested(id: i64, g_a_hash: Vec<u8>) -> base::PhoneCall {
    base::PhoneCall::PhoneCallRequested(Box::new(types::PhoneCallRequested {
        video: false,
        id,
        access_hash: 5,
        date: 1,
        admin_id: ALICE,
        participant_id: BOB,
        g_a_hash,
        protocol: protocol(),
    }))
}

fn accepted(g_b: Vec<u8>) -> base::PhoneCall {
    base::PhoneCall::PhoneCallAccepted(Box::new(types::PhoneCallAccepted {
        video: false,
        id: CALL,
        access_hash: 5,
        date: 1,
        admin_id: ALICE,
        participant_id: BOB,
        g_b,
        protocol: protocol(),
    }))
}

fn confirmed(g_a_or_b: Vec<u8>, key_fingerprint: i64) -> base::PhoneCall {
    let server = |port| {
        base::PhoneConnection::PhoneConnectionWebrtc(Box::new(types::PhoneConnectionWebrtc {
            turn: true,
            stun: false,
            id: 9,
            ip: "192.0.2.1".into(),
            ipv6: String::new(),
            port,
            username: "relay-user".into(),
            password: "relay-password".into(),
        }))
    };
    base::PhoneCall::PhoneCall(Box::new(types::PhoneCall {
        p2p_allowed: true,
        video: false,
        conference_supported: false,
        id: CALL,
        access_hash: 5,
        date: 1,
        admin_id: ALICE,
        participant_id: BOB,
        g_a_or_b,
        key_fingerprint,
        protocol: protocol(),
        // The second port can't be one.
        connections: vec![server(3478), server(70_000)],
        start_date: 1,
        custom_parameters: None,
    }))
}

fn discarded(reason: Option<Reason>) -> base::PhoneCall {
    base::PhoneCall::PhoneCallDiscarded(Box::new(types::PhoneCallDiscarded {
        need_rating: false,
        need_debug: false,
        video: false,
        id: CALL,
        reason,
        duration: None,
    }))
}

/// Skips to the call becoming ready.
async fn ready(call: &Call) -> Arc<CallReady> {
    loop {
        match soon(call.recv()).await {
            Some(CallEvent::Ready(ready)) => return ready,
            Some(CallEvent::Ended(end)) => panic!("ended: {end:?}"),
            Some(_) => {}
            None => panic!("no more events"),
        }
    }
}

/// Skips to the end of a call that must not become ready any more, and checks nothing comes after it.
async fn ended(call: &Call) -> CallEnd {
    loop {
        match soon(call.recv()).await {
            Some(CallEvent::Ended(end)) => {
                assert!(soon(call.recv()).await.is_none());
                assert_eq!(call.state(), CallState::Ended(end.clone()));
                assert!(call.key().is_none() && call.emoji().is_none());
                return end;
            }
            Some(CallEvent::Ready(_)) => panic!("the call became ready"),
            Some(_) => {}
            None => panic!("no more events"),
        }
    }
}

#[tokio::test]
async fn both_sides_agree_on_a_key_talk_and_hang_up() {
    let (alice, mut bob) = (user(ALICE), user(BOB));
    let placed = soon(alice.calls.call(BOB)).await.unwrap();
    assert_eq!((placed.id(), placed.user_id(), placed.is_outgoing()), (CALL, BOB, true));
    assert_eq!(placed.state(), CallState::Calling);
    let g_a_hash = commitment(&alice.request("phone.requestCall").await);

    let incoming = bob.ring(CALL, g_a_hash.clone()).await;
    assert_eq!((incoming.id(), incoming.user_id(), incoming.is_outgoing()), (CALL, ALICE, false));
    alice.tell(waiting(true)).await;
    assert!(matches!(soon(placed.recv()).await, Some(CallEvent::Ringing)));

    soon(incoming.accept()).await.unwrap();
    let g_b = payload(&bob.request("phone.acceptCall").await);
    // Telegram may send any step again; each counts once.
    alice.tell(accepted(g_b.clone())).await;
    alice.tell(accepted(g_b)).await;
    assert!(matches!(soon(placed.recv()).await, Some(CallEvent::Accepted)));
    let (g_a, fingerprint) = confirmation(&alice.request("phone.confirmCall").await);
    assert_eq!(Sha256::digest(&g_a).to_vec(), g_a_hash);
    let at_alice = ready(&placed).await;

    // Alice's engine is faster than Bob's key.
    bob.signal(b"early").await;
    bob.tell(confirmed(g_a.clone(), fingerprint)).await;
    bob.tell(confirmed(g_a, fingerprint)).await;
    let at_bob = ready(&incoming).await;
    assert_eq!(at_alice.key.as_bytes(), at_bob.key.as_bytes());
    assert_eq!(at_alice.emoji, at_bob.emoji);
    assert_eq!(incoming.key().unwrap().as_bytes(), at_bob.key.as_bytes());
    assert_eq!((placed.emoji(), placed.state()), (Some(at_bob.emoji), CallState::Ready));
    assert_eq!(at_bob.library_versions, ["9.0.0"]);
    let [CallConnection::Webrtc { port: 3478, password, turn: true, .. }] = &at_bob.connections[..] else {
        panic!("{:?}", at_bob.connections);
    };
    assert_eq!(password, "relay-password");

    // What gets logged gives nothing away.
    let logged = format!("{incoming:?} {:?}", CallEvent::Ready(at_bob.clone()));
    let key = format!("{:?}", &at_bob.key.as_bytes()[..4]);
    assert!(!logged.contains("relay-password") && !logged.contains(key.trim_matches(['[', ']'])), "{logged}");

    assert!(matches!(soon(incoming.recv()).await, Some(CallEvent::Signaling(data)) if data == b"early"));
    soon(placed.send_signaling(b"offer")).await.unwrap();
    assert_eq!(payload(&alice.request("phone.sendSignalingData").await), b"offer");
    bob.signal(b"offer").await;
    assert!(matches!(soon(incoming.recv()).await, Some(CallEvent::Signaling(data)) if data == b"offer"));

    soon(placed.hang_up()).await.unwrap();
    assert_eq!(alice.discarded().await, Reason::PhoneCallDiscardReasonHangup);
    assert_eq!(ended(&placed).await, CallEnd::HungUp);
    bob.tell(discarded(Some(Reason::PhoneCallDiscardReasonHangup))).await;
    assert_eq!(ended(&incoming).await, CallEnd::Remote(Some(PhoneCallDiscardReason::HungUp)));
    assert_eq!((alice.sent("phone.confirmCall"), bob.sent("phone.discardCall")), (1, 0));
    assert!(matches!(incoming.send_signaling(b"late").await, Err(Error::InvalidArgument(_))));
}

/// Bob answers a call whose caller committed to `g_a_hash`: his side, the call and his `g_b`.
async fn answered(g_a_hash: Vec<u8>) -> (Side, Call, Vec<u8>) {
    let mut bob = user(BOB);
    let incoming = bob.ring(CALL, g_a_hash).await;
    soon(incoming.accept()).await.unwrap();
    let g_b = payload(&bob.request("phone.acceptCall").await);
    (bob, incoming, g_b)
}

/// Bob ends the call when he gets `g_a` and `fingerprint`, because of the check that says `why`.
async fn refuses((bob, incoming, _): (Side, Call, Vec<u8>), g_a: Vec<u8>, fingerprint: i64, why: &str) {
    bob.tell(confirmed(g_a, fingerprint)).await;
    let end = ended(&incoming).await;
    assert!(matches!(end, CallEnd::Security(what) if what.contains(why)), "{why}: {end:?}");
    assert_eq!(bob.discarded().await, Reason::PhoneCallDiscardReasonDisconnect, "{why}");
}

#[tokio::test]
async fn the_callee_refuses_someone_in_the_middle_and_another_fingerprint() {
    // Mallory answers Bob in Alice's place: her g_a is a good one and the fingerprint is that of the key she and Bob
    // share, so only what Alice committed to gives her away.
    let (alice, mallory) = (user(ALICE), user(3));
    let _placed = soon(alice.calls.call(BOB)).await.unwrap();
    let bob = answered(commitment(&alice.request("phone.requestCall").await)).await;
    let _placed_too = soon(mallory.calls.call(BOB)).await.unwrap();
    mallory.tell(accepted(bob.2.clone())).await;
    let (g_a, fingerprint) = confirmation(&mallory.request("phone.confirmCall").await);
    refuses(bob, g_a, fingerprint, "hash").await;

    let alice = user(ALICE);
    let _placed = soon(alice.calls.call(BOB)).await.unwrap();
    let bob = answered(commitment(&alice.request("phone.requestCall").await)).await;
    alice.tell(accepted(bob.2.clone())).await;
    let (g_a, fingerprint) = confirmation(&alice.request("phone.confirmCall").await);
    refuses(bob, g_a, fingerprint ^ 1, "fingerprint").await;
}

#[tokio::test]
async fn the_callee_refuses_a_g_a_that_gives_a_known_key() {
    let mut below_prime = prime();
    below_prime[255] -= 1;
    // 1 to any power is 1, and p - 1 is 1 or p - 1, so whoever sends them knows the key. They commit to them properly.
    let mut key = [0u8; 256];
    key[255] = 1;
    let hash = Sha1::digest(key);
    let fingerprint = i64::from_le_bytes(hash[12..].try_into().unwrap());
    for g_a in [vec![1], below_prime] {
        let bob = answered(Sha256::digest(&g_a).to_vec()).await;
        refuses(bob, g_a, fingerprint, "range").await;
    }
}

#[tokio::test]
async fn a_protocol_version_that_was_not_offered_is_refused() {
    let alice = user(ALICE);
    alice.script.on_call("phone.confirmCall", |call| {
        let (g_a, fingerprint) = confirmation(call);
        let base::PhoneCall::PhoneCall(mut call) = confirmed(g_a, fingerprint) else { unreachable!() };
        let base::PhoneCallProtocol::PhoneCallProtocol(protocol) = &mut call.protocol;
        protocol.library_versions = vec!["2.4.4".into(), "9.0.0".into()];
        phone_call(base::PhoneCall::PhoneCall(call))
    });
    let placed = soon(alice.calls.call(BOB)).await.unwrap();
    let (_bob, _incoming, g_b) = answered(vec![0; 32]).await;
    alice.tell(accepted(g_b)).await;
    assert!(matches!(ended(&placed).await, CallEnd::Failed(_)));
}

#[tokio::test]
async fn a_call_that_ends_during_the_key_agreement_never_becomes_ready() {
    // Telegram answers either side's step with the end of the call.
    let over = || phone_call(discarded(Some(Reason::PhoneCallDiscardReasonHangup)));
    let hung_up = CallEnd::Remote(Some(PhoneCallDiscardReason::HungUp));
    let mut bob = user(BOB);
    bob.script.on_call("phone.acceptCall", move |_| over());
    let incoming = bob.ring(CALL, vec![0; 32]).await;
    assert!(soon(incoming.accept()).await.is_err());
    assert_eq!(ended(&incoming).await, hung_up);
    assert_eq!(bob.sent("phone.discardCall"), 0);

    let alice = user(ALICE);
    alice.script.on_call("phone.confirmCall", move |_| over());
    let placed = soon(alice.calls.call(BOB)).await.unwrap();
    let (_bob, _incoming, g_b) = answered(vec![0; 32]).await;
    alice.tell(accepted(g_b.clone())).await;
    assert_eq!(ended(&placed).await, hung_up);

    // Bob hangs up while his own `accept` is still at work: before its request went out, and while it is out.
    for requests in [0, 1] {
        let mut bob = user(BOB);
        let incoming = bob.ring(CALL, vec![0; 32]).await;
        let mut accepting = pin!(incoming.accept());
        // Polled by hand, so `accept` stands still from here until the hang-up is through.
        while incoming.state() != CallState::Connecting || bob.sent("phone.acceptCall") < requests {
            assert!(accepting.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
            tokio::task::yield_now().await;
        }
        soon(incoming.hang_up()).await.unwrap();
        assert!(soon(accepting).await.is_err(), "{requests} requests out");
        assert_eq!(ended(&incoming).await, CallEnd::HungUp);
        assert_eq!(bob.sent("phone.acceptCall"), requests);
    }

    // The call was ready, but ended before anyone read that: `ended` fails on a `Ready`.
    let alice = user(ALICE);
    let placed = soon(alice.calls.call(BOB)).await.unwrap();
    alice.tell(accepted(g_b)).await;
    let ready = async {
        while placed.state() != CallState::Ready {
            tokio::task::yield_now().await;
        }
    };
    soon(ready).await;
    placed.hang_up().await.unwrap();
    assert_eq!(ended(&placed).await, CallEnd::HungUp);
}

#[tokio::test]
async fn a_handler_that_fails_or_panics_hangs_up() {
    for panics in [false, true] {
        let plugin = Calls::new().on_incoming(move |call| async move {
            call.accept().await?;
            assert!(!panics, "the handler panics");
            Err(Error::Timeout)
        });
        let builder = TestBuilder::new().user(BOB, false);
        let bob = side_with(builder, 3, prime(), plugin, mpsc::unbounded_channel().1);
        bob.tell(requested(CALL, vec![0; 32])).await;
        assert_eq!(bob.discarded().await, Reason::PhoneCallDiscardReasonHangup, "panics: {panics}");
        assert_eq!(bob.sent("phone.acceptCall"), 1);
    }
}

#[tokio::test]
async fn an_answer_to_the_request_about_another_call_is_refused() {
    let alice = user(ALICE);
    let placed = soon(alice.calls.call(BOB)).await.unwrap();
    // The id of the call that is going on.
    assert!(matches!(soon(alice.calls.call(BOB)).await, Err(Error::Unexpected(_))));
    alice.tell(waiting(true)).await;
    assert!(matches!(soon(placed.recv()).await, Some(CallEvent::Ringing)));

    let alice = user(ALICE);
    alice.script.on_call("phone.requestCall", |_| {
        let base::PhoneCall::PhoneCallWaiting(mut call) = waiting(false) else { unreachable!() };
        call.participant_id = 99;
        phone_call(base::PhoneCall::PhoneCallWaiting(call))
    });
    assert!(matches!(soon(alice.calls.call(BOB)).await, Err(Error::Unexpected(_))));
    assert_eq!(alice.discarded().await, Reason::PhoneCallDiscardReasonMissed);
}

#[tokio::test]
async fn the_invite_of_a_conference_stays_out_of_the_logs() {
    let mut bob = user(BOB);
    let incoming = bob.ring(CALL, vec![0; 32]).await;
    let slug = types::PhoneCallDiscardReasonMigrateConferenceCall { slug: "invite-slug".into() };
    bob.tell(discarded(Some(Reason::PhoneCallDiscardReasonMigrateConferenceCall(Box::new(slug))))).await;
    let end = ended(&incoming).await;
    let logged = format!("{incoming:?} {:?} {:?}", incoming.state(), CallEvent::Ended(end.clone()));
    assert!(!logged.contains("invite-slug"), "{logged}");
    assert_eq!(end, CallEnd::Remote(Some(PhoneCallDiscardReason::MigrateConferenceCall("invite-slug".into()))));
}

#[tokio::test]
async fn the_caller_refuses_a_g_b_out_of_range_and_another_fingerprint() {
    let mut below_prime = prime();
    below_prime[255] -= 1;
    for g_b in [vec![], vec![1], below_prime, prime()] {
        let alice = user(ALICE);
        let placed = soon(alice.calls.call(BOB)).await.unwrap();
        alice.tell(accepted(g_b.clone())).await;
        let end = ended(&placed).await;
        assert!(matches!(end, CallEnd::Security(_)), "{g_b:?}: {end:?}");
        assert_eq!(alice.discarded().await, Reason::PhoneCallDiscardReasonDisconnect);
        assert_eq!(alice.sent("phone.confirmCall"), 0, "g_a went out for {g_b:?}");
    }

    let (alice, mut bob) = (user(ALICE), user(BOB));
    alice.script.on_call("phone.confirmCall", |call| {
        let (g_a, fingerprint) = confirmation(call);
        phone_call(confirmed(g_a, fingerprint ^ 1))
    });
    let placed = soon(alice.calls.call(BOB)).await.unwrap();
    let incoming = bob.ring(CALL, commitment(&alice.request("phone.requestCall").await)).await;
    soon(incoming.accept()).await.unwrap();
    alice.tell(accepted(payload(&bob.request("phone.acceptCall").await))).await;
    let end = ended(&placed).await;
    assert!(matches!(end, CallEnd::Security(_)), "{end:?}");
    assert_eq!(alice.discarded().await, Reason::PhoneCallDiscardReasonDisconnect);
}

#[tokio::test]
async fn neither_side_uses_a_bad_generator_or_an_unknown_prime() {
    let mut other_prime = prime();
    other_prime[255] ^= 2;
    // 2 is in range, but doesn't generate the right subgroup of this prime.
    for (g, p) in [(1, prime()), (8, prime()), (2, prime()), (3, other_prime), (3, vec![23])] {
        let alice = side(ALICE, g, p.clone());
        let refused = soon(alice.calls.call(BOB)).await;
        assert!(matches!(refused, Err(Error::Security(_))), "g = {g}: {refused:?}");
        assert_eq!(alice.sent("phone.requestCall"), 0);

        let mut bob = side(BOB, g, p);
        let incoming = bob.ring(CALL, vec![0; 32]).await;
        let refused = soon(incoming.accept()).await;
        assert!(matches!(refused, Err(Error::Security(_))), "g = {g}: {refused:?}");
        assert!(matches!(ended(&incoming).await, CallEnd::Security(_)));
        assert_eq!(bob.discarded().await, Reason::PhoneCallDiscardReasonDisconnect);
        assert_eq!(bob.sent("phone.acceptCall"), 0);
    }
}

#[tokio::test]
async fn a_bot_and_an_engine_without_versions_are_refused() {
    let (bot, _recorder) = Client::recording();
    let plugin = Calls::new();
    let calls = plugin.handle();
    assert!(matches!(bot.plugin(plugin), Err(Error::InvalidArgument(_))));
    assert!(matches!(calls.call(BOB).await, Err(Error::InvalidArgument(_))));

    let (client, _script) = TestBuilder::new().user(ALICE, false).scripted();
    let none: [&str; 0] = [];
    assert!(matches!(client.plugin(Calls::new().library_versions(none)), Err(Error::InvalidArgument(_))));
}

#[tokio::test]
async fn a_call_is_declined_or_given_up_before_it_is_answered() {
    let (alice, mut bob) = (user(ALICE), user(BOB));
    let placed = soon(alice.calls.call(BOB)).await.unwrap();
    assert!(matches!(placed.accept().await, Err(Error::InvalidArgument(_))));
    assert!(matches!(placed.decline().await, Err(Error::InvalidArgument(_))));
    assert!(matches!(placed.send_signaling(b"early").await, Err(Error::InvalidArgument(_))));
    placed.hang_up().await.unwrap();
    assert_eq!(alice.discarded().await, Reason::PhoneCallDiscardReasonMissed);
    assert_eq!(ended(&placed).await, CallEnd::HungUp);

    let incoming = bob.ring(CALL, vec![0; 32]).await;
    incoming.decline().await.unwrap();
    assert_eq!(bob.discarded().await, Reason::PhoneCallDiscardReasonBusy);
    assert_eq!(ended(&incoming).await, CallEnd::HungUp);
    assert!(matches!(incoming.accept().await, Err(Error::InvalidArgument(_))));
    // Ending it again changes nothing and tells nobody.
    incoming.hang_up().await.unwrap();
    assert_eq!((bob.sent("phone.discardCall"), bob.sent("phone.acceptCall")), (1, 0));
}

#[tokio::test]
async fn a_call_that_is_over_elsewhere_ends_here_or_never_rings() {
    let mut bob = user(BOB);
    let incoming = bob.ring(CALL, vec![0; 32]).await;
    bob.request("phone.receivedCall").await;
    bob.tell(discarded(None)).await;
    assert_eq!(ended(&incoming).await, CallEnd::Remote(None));

    // An update that came late, about a call Telegram has closed.
    bob.script.fail_next("phone.receivedCall", RpcError::new(400, "CALL_ALREADY_DECLINED", None));
    bob.tell(requested(CALL + 1, vec![0; 32])).await;
    bob.request("phone.receivedCall").await;
    let next = bob.ring(CALL + 2, vec![0; 32]).await;
    assert_eq!(next.id(), CALL + 2);
    assert!(bob.incoming.try_recv().is_err());

    // Telegram having trouble with that request is no reason to miss a call.
    bob.request("phone.receivedCall").await;
    bob.script.fail_next("phone.receivedCall", RpcError::new(500, "CALL_OCCUPY_FAILED", None));
    let rings = bob.ring(CALL + 3, vec![0; 32]).await;
    assert_eq!((rings.id(), rings.state()), (CALL + 3, CallState::Ringing));
}

#[tokio::test]
async fn an_update_that_overtakes_the_answer_to_the_request_still_counts() {
    let alice = user(ALICE);
    let script = alice.script.clone();
    alice.script.on_call("phone.requestCall", move |_| {
        // More about calls nobody knows than are kept, then the one that counts.
        let others = (1000..1100).map(|id| base::PhoneCall::PhoneCallEmpty(types::PhoneCallEmpty { id }));
        others.chain([waiting(true)]).for_each(|call| overtake(&script, call));
        phone_call(waiting(false))
    });
    let placed = soon(alice.calls.call(BOB)).await.unwrap();
    assert!(matches!(soon(placed.recv()).await, Some(CallEvent::Ringing)));
}

#[tokio::test]
async fn nobody_is_left_ringing_by_a_dropped_call_or_a_stopped_client() {
    let alice = user(ALICE);
    // Dropped at once, before Telegram was asked to ring anyone, and dropped after the call was placed but before
    // anyone read that.
    for waited in [0, 200] {
        {
            let calling = pin!(alice.calls.call(BOB));
            assert!(calling.poll(&mut Context::from_waker(Waker::noop())).is_pending());
            turns(waited).await;
        }
        turns(200).await;
        let placed = usize::from(waited > 0);
        assert_eq!((alice.sent("phone.requestCall"), alice.sent("phone.discardCall")), (placed, placed));
    }
    assert_eq!(alice.discarded().await, Reason::PhoneCallDiscardReasonMissed);

    let placed = soon(alice.calls.call(BOB)).await.unwrap();
    alice.client.stop();
    soon(alice.client.run()).await.unwrap();
    assert_eq!(ended(&placed).await, CallEnd::HungUp);
    assert_eq!(alice.discarded().await, Reason::PhoneCallDiscardReasonMissed);
}

#[tokio::test]
async fn a_call_still_being_placed_as_the_client_stops_is_hung_up() {
    let alice = patient_alice();
    alice.script.fail_next("phone.requestCall", flood_wait(1));
    let calls = alice.calls.clone();
    let placing = tokio::spawn(async move { calls.call(BOB).await });
    alice.request("phone.requestCall").await;
    alice.client.stop();
    soon(alice.client.run()).await.unwrap();
    assert_eq!(alice.sent("phone.discardCall"), 1, "run returned with the call still ringing");
    assert!(matches!(soon(placing).await.unwrap(), Err(Error::Disconnected)));
}

#[tokio::test]
async fn telegram_not_answering_a_hang_up_does_not_hold_up_the_stop() {
    let alice = patient_alice();
    let placed = soon(alice.calls.call(BOB)).await.unwrap();
    alice.script.fail_next("phone.discardCall", flood_wait(30));
    alice.client.stop();
    let start = Instant::now();
    soon(alice.client.run()).await.unwrap();
    assert!(start.elapsed() < Duration::from_secs(20), "{:?}", start.elapsed());
    assert_eq!(ended(&placed).await, CallEnd::HungUp);
}

#[tokio::test]
async fn stop_ends_a_call_a_running_handler_waits_on() {
    let alice = user(ALICE);
    let (connected, mut is_connected) = mpsc::unbounded_channel();
    let calls = alice.calls.clone();
    alice.client.on_message(filters::all(), move |_| {
        let (calls, connected) = (calls.clone(), connected.clone());
        async move {
            let call = calls.call(BOB).await?;
            while let Some(event) = call.recv().await {
                if let CallEvent::Ready(_) = event {
                    let _ = connected.send(());
                }
            }
            // Too late for another one, which nothing would end.
            assert!(matches!(calls.call(BOB).await, Err(Error::Disconnected)));
            Ok(())
        }
    });
    let client = alice.client.clone();
    let run = tokio::spawn(async move { client.run().await });
    alice.script.push_stream(TestMessage::private(7, "call him")).await.unwrap();
    alice.request("phone.requestCall").await;
    let (_bob, _incoming, g_b) = answered(vec![0; 32]).await;
    alice.tell(accepted(g_b)).await;
    soon(is_connected.recv()).await.unwrap();

    alice.client.stop();
    let ran = tokio::time::timeout(Duration::from_secs(10), run).await;
    ran.expect("run waits for the handler, and the handler for its call").unwrap().unwrap();
    assert_eq!(alice.discarded().await, Reason::PhoneCallDiscardReasonHangup);
    assert_eq!(alice.sent("phone.requestCall"), 1);
}

#[tokio::test]
async fn stop_waits_for_a_hang_up_on_its_way() {
    let alice = patient_alice();
    let placed = soon(alice.calls.call(BOB)).await.unwrap();
    alice.script.fail_next("phone.discardCall", flood_wait(1));
    assert!(tokio::time::timeout(Duration::from_millis(100), placed.hang_up()).await.is_err());
    alice.client.stop();
    soon(alice.client.run()).await.unwrap();
    assert_eq!(alice.sent("phone.discardCall"), 2, "run returned before the second try");
}

#[tokio::test]
async fn an_accept_nobody_waits_for_hangs_up() {
    let mut bob = user(BOB);
    let incoming = bob.ring(CALL, vec![0; 32]).await;
    {
        let mut accepting = pin!(incoming.accept());
        while bob.sent("phone.acceptCall") == 0 {
            assert!(accepting.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
            tokio::task::yield_now().await;
        }
    }
    assert_eq!(ended(&incoming).await, CallEnd::HungUp);
    assert_eq!(bob.discarded().await, Reason::PhoneCallDiscardReasonHangup);
}

#[tokio::test]
async fn a_call_another_device_answered_is_left_to_it() {
    for error in ["CALL_ALREADY_ACCEPTED", "CALL_ALREADY_DECLINED"] {
        let mut bob = user(BOB);
        let incoming = bob.ring(CALL, vec![0; 32]).await;
        bob.script.fail_next("phone.acceptCall", RpcError::new(400, error, None));
        assert!(soon(incoming.accept()).await.unwrap_err().is(error));
        assert_eq!(ended(&incoming).await, CallEnd::Remote(None));
        turns(50).await;
        assert_eq!(bob.sent("phone.discardCall"), 0);
    }
}

#[tokio::test]
async fn a_call_whose_answer_was_lost_is_hung_up_once_telegram_tells_of_it() {
    // Told after the request failed.
    let alice = user(ALICE);
    alice.script.fail_next("phone.requestCall", Error::Disconnected);
    assert!(matches!(soon(alice.calls.call(BOB)).await, Err(Error::Disconnected)));
    alice.tell(waiting(true)).await;
    assert_eq!(alice.discarded().await, Reason::PhoneCallDiscardReasonMissed);

    // Told before.
    let alice = user(ALICE);
    let script = alice.script.clone();
    alice.script.on_call("phone.requestCall", move |_| {
        overtake(&script, waiting(true));
        Reply::Error(Error::Timeout)
    });
    assert!(matches!(soon(alice.calls.call(BOB)).await, Err(Error::Timeout)));
    assert_eq!(alice.discarded().await, Reason::PhoneCallDiscardReasonMissed);

    // The next try to reach the same user isn't taken for the lost call.
    let alice = user(ALICE);
    alice.script.fail_next("phone.requestCall", Error::Disconnected);
    assert!(soon(alice.calls.call(BOB)).await.is_err());
    let script = alice.script.clone();
    alice.script.on_call("phone.requestCall", move |_| {
        overtake(&script, waiting(true));
        phone_call(waiting(false))
    });
    let placed = soon(alice.calls.call(BOB)).await.unwrap();
    assert!(matches!(soon(placed.recv()).await, Some(CallEvent::Ringing)));
    turns(50).await;
    assert_eq!((placed.state(), alice.sent("phone.discardCall")), (CallState::Ringing, 0));
}

#[tokio::test]
async fn a_hang_up_nobody_waits_for_still_reaches_telegram() {
    let alice = patient_alice();
    let placed = soon(alice.calls.call(BOB)).await.unwrap();
    alice.script.fail_next("phone.discardCall", flood_wait(1));
    assert!(tokio::time::timeout(Duration::from_millis(100), placed.hang_up()).await.is_err());
    assert_eq!(alice.discarded().await, Reason::PhoneCallDiscardReasonMissed);
    // The first one was turned away.
    assert_eq!(alice.discarded().await, Reason::PhoneCallDiscardReasonMissed);
}

#[tokio::test(start_paused = true)]
async fn an_unanswered_call_ends_when_telegrams_config_says() {
    let (alice, mut bob) = (user(ALICE), user(BOB));
    for side in [&alice, &bob] {
        let config = config(5_000, 60_000).to_bytes();
        side.script.on_call("help.getConfig", move |_| Reply::Raw(config.clone()));
    }
    let about = |start: Instant, secs: u64| (secs..=secs + 1).contains(&start.elapsed().as_secs());

    // No device of Bob's gets the call.
    let start = Instant::now();
    let placed = soon(alice.calls.call(BOB)).await.unwrap();
    assert_eq!(ended(&placed).await, CallEnd::TimedOut);
    assert!(about(start, 5), "{:?}", start.elapsed());
    assert_eq!(alice.discarded().await, Reason::PhoneCallDiscardReasonMissed);

    // One gets it and rings, which leaves time to answer.
    let start = Instant::now();
    let placed = soon(alice.calls.call(BOB)).await.unwrap();
    alice.tell(waiting(true)).await;
    assert_eq!(ended(&placed).await, CallEnd::TimedOut);
    assert!(about(start, 60), "{:?}", start.elapsed());

    let start = Instant::now();
    let incoming = bob.ring(CALL, vec![0; 32]).await;
    assert_eq!(ended(&incoming).await, CallEnd::TimedOut);
    assert!(about(start, 60), "{:?}", start.elapsed());
    assert_eq!(bob.discarded().await, Reason::PhoneCallDiscardReasonMissed);

    // Bob answers, and Alice's key never comes.
    let incoming = bob.ring(CALL, vec![0; 32]).await;
    let start = Instant::now();
    incoming.accept().await.unwrap();
    assert_eq!(ended(&incoming).await, CallEnd::TimedOut);
    assert!(about(start, 30), "{:?}", start.elapsed());
    assert_eq!(bob.discarded().await, Reason::PhoneCallDiscardReasonDisconnect);
}

fn config(call_receive_timeout_ms: i32, call_ring_timeout_ms: i32) -> base::Config {
    base::Config::Config(Box::new(types::Config {
        default_p2p_contacts: false,
        preload_featured_stickers: false,
        revoke_pm_inbox: false,
        blocked_mode: false,
        force_try_ipv6: false,
        fpnv_allowed: false,
        date: 1,
        expires: 2,
        test_mode: false,
        this_dc: 2,
        dc_options: Vec::new(),
        dc_txt_domain_name: String::new(),
        chat_size_max: 200,
        megagroup_size_max: 200_000,
        forwarded_count_max: 100,
        online_update_period_ms: 210_000,
        offline_blur_timeout_ms: 5000,
        offline_idle_timeout_ms: 30_000,
        online_cloud_timeout_ms: 300_000,
        notify_cloud_delay_ms: 30_000,
        notify_default_delay_ms: 1500,
        push_chat_period_ms: 60_000,
        push_chat_limit: 2,
        edit_time_limit: 172_800,
        revoke_time_limit: 86_400,
        revoke_pm_time_limit: i32::MAX,
        rating_e_decay: 2_419_200,
        stickers_recent_limit: 200,
        channels_read_media_period: 604_800,
        tmp_sessions: None,
        call_receive_timeout_ms,
        call_ring_timeout_ms,
        call_connect_timeout_ms: 30_000,
        call_packet_timeout_ms: 10_000,
        me_url_prefix: "https://t.me/".into(),
        autoupdate_url_prefix: None,
        gif_search_username: None,
        venue_search_username: None,
        img_search_username: None,
        static_maps_provider: None,
        caption_length_max: 1024,
        message_length_max: 4096,
        webfile_dc_id: 4,
        suggested_lang_code: None,
        lang_pack_version: None,
        base_lang_pack_version: None,
        reactions_default: None,
        autologin_token: None,
    }))
}
