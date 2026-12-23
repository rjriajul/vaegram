//! One call: what the app sees and does with it, and the state behind it.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::dh::Half;
use super::{CallsHandle, HangUp};
use crate::enums::PhoneCallDiscardReason;
use crate::errors::{Error, Result};
use crate::raw::{base, functions, types};

/// The most signaling packets kept for [`Call::recv`]; past it, new ones are dropped, as signaling may lose packets.
const MAX_SIGNALING: usize = 256;

/// A phone call with one user, incoming or placed with [`CallsHandle::call`]. Clones are the same call.
///
/// Dropping it doesn't end the call: [`hang_up`](Self::hang_up) does.
#[derive(Clone)]
pub struct Call {
    pub(super) calls: CallsHandle,
    pub(super) line: Arc<Line>,
}

impl fmt::Debug for Call {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Call")
            .field("id", &self.line.id)
            .field("user_id", &self.line.user_id)
            .field("outgoing", &self.line.outgoing)
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}

impl Call {
    /// The call's id, the one [`PhoneCallEnded::id`](crate::types::PhoneCallEnded::id) has in the message Telegram
    /// leaves in the chat afterwards.
    pub fn id(&self) -> i64 {
        self.line.id
    }

    /// The user on the other side.
    pub fn user_id(&self) -> i64 {
        self.line.user_id
    }

    /// Whether this account placed the call. A media engine asks for it, since the two sides encrypt differently.
    pub fn is_outgoing(&self) -> bool {
        self.line.outgoing
    }

    /// Whether the caller started it as a video call.
    pub fn is_video(&self) -> bool {
        self.line.video
    }

    /// Where the call is now.
    pub fn state(&self) -> CallState {
        self.line.lock().state.clone()
    }

    /// The key both sides agreed on; `None` until the call is [`Ready`](CallState::Ready) and after it ended.
    pub fn key(&self) -> Option<CallKey> {
        self.line.lock().ready.as_ref().map(|ready| ready.key.clone())
    }

    /// The four emoji of the key; `None` when [`key`](Self::key) is. When both people see the same four, nobody sits
    /// between them.
    pub fn emoji(&self) -> Option<[&'static str; 4]> {
        self.line.lock().ready.as_ref().map(|ready| ready.emoji)
    }

    /// Answers an incoming call that still rings. The key is agreed after it returns:
    /// [`CallEvent::Ready`] says when.
    ///
    /// When it fails, the call has ended, unless it was not an incoming ringing one to begin with
    /// ([`Error::InvalidArgument`]). Dropping the future while it answers hangs up.
    pub async fn accept(&self) -> Result<()> {
        let connect = self.calls.timeouts(&self.calls.client()?).await.connect;
        {
            let mut now = self.line.lock();
            if self.line.outgoing || now.state != CallState::Ringing {
                return Err(Error::InvalidArgument("only an incoming call that still rings can be accepted"));
            }
            now.state = CallState::Connecting;
        }
        // Whoever gave up on answering wouldn't expect the call to connect after all.
        let guard = HangUp(Some(self.clone()));
        let reason = base::PhoneCallDiscardReason::PhoneCallDiscardReasonDisconnect;
        self.calls.end_after(&self.line, CallState::Connecting, connect, reason);
        let answered = self.calls.answer(&self.line).await;
        if let Err(error) = &answered {
            self.calls.fail(&self.line, error);
        }
        guard.keep();
        answered
    }

    /// Refuses an incoming call that still rings, on all devices of the account. The caller sees the line as busy.
    pub async fn decline(&self) -> Result<()> {
        let not_ringing = Error::InvalidArgument("only an incoming call that still rings can be declined");
        if self.line.outgoing {
            return Err(not_ringing);
        }
        let reason = base::PhoneCallDiscardReason::PhoneCallDiscardReasonBusy;
        let told = self.calls.finish(&self.line, Some(&CallState::Ringing), CallEnd::HungUp, reason);
        told.ok_or(not_ringing)?.await.map_err(|_| Error::Disconnected)?
    }

    /// Ends the call, wherever it is; one that ended already stays as it is. The call ends on this side even when
    /// telling Telegram fails, and Telegram isn't told again then. Dropping the future doesn't keep it from being told.
    pub async fn hang_up(&self) -> Result<()> {
        match self.end_now() {
            Some(told) => told.await.map_err(|_| Error::Disconnected)?,
            None => Ok(()),
        }
    }

    /// Ends the call here and has Telegram told; `None` when it had ended before.
    pub(super) fn end_now(&self) -> Option<JoinHandle<Result<()>>> {
        use base::PhoneCallDiscardReason as R;
        let reason = match (self.state(), self.line.outgoing) {
            (CallState::Calling | CallState::Ringing, true) => R::PhoneCallDiscardReasonMissed,
            (CallState::Ringing, false) => R::PhoneCallDiscardReasonBusy,
            _ => R::PhoneCallDiscardReasonHangup,
        };
        self.calls.finish(&self.line, None, CallEnd::HungUp, reason)
    }

    /// Sends the other side a packet your media engine made for its signaling channel. The packet goes out as it is:
    /// the engine encrypts it. The call has to be [`Ready`](CallState::Ready).
    pub async fn send_signaling(&self, data: impl Into<Vec<u8>>) -> Result<()> {
        let data = data.into();
        if self.state() != CallState::Ready {
            return Err(Error::InvalidArgument("a call takes signaling only once it is ready and until it ends"));
        }
        let request = functions::phone::SendSignalingData { peer: self.line.peer(), data };
        self.calls.client()?.invoke(&request).await?;
        Ok(())
    }

    /// Waits for the next thing that happens in the call. [`CallEvent::Ended`] is the last one; after it, this returns
    /// `None`. Each event comes out once, whichever clone of the call asks. Signaling comes only after
    /// [`CallEvent::Ready`].
    pub async fn recv(&self) -> Option<CallEvent> {
        loop {
            let changed = self.line.changed.notified();
            {
                let mut now = self.line.lock();
                let event = now.next();
                let ended = matches!(now.state, CallState::Ended(_));
                let signaling = now.state == CallState::Ready && !now.signaling.is_empty();
                if ended || signaling || !now.events.is_empty() {
                    // One wake-up can stand for several events, so whoever else waits has to look too.
                    self.line.changed.notify_one();
                }
                if event.is_some() || ended {
                    return event;
                }
            }
            changed.await;
        }
    }
}

/// Where a [`Call`] is.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CallState {
    /// Placed from here; no device of the other side has it yet.
    Calling,
    /// The callee's device rings.
    Ringing,
    /// Accepted; the two sides are agreeing on the key.
    Connecting,
    /// The key is agreed and checked, and the media engine can start.
    Ready,
    /// Over.
    Ended(CallEnd),
}

/// Why a [`Call`] ended.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CallEnd {
    /// This side declined or hung up, or its client stopped.
    HungUp,
    /// Telegram ended it, with its reason if it gave one: the other side declined or hung up, or another device of
    /// this account answered or declined. The slug of
    /// [`MigrateConferenceCall`](PhoneCallDiscardReason::MigrateConferenceCall) lets whoever has it into that call, so
    /// the `Debug` output leaves it out.
    Remote(Option<PhoneCallDiscardReason>),
    /// Nobody answered in time, or the key wasn't agreed in time.
    TimedOut,
    /// A check of the key agreement failed; the text says which. Someone may have tried to listen in.
    Security(&'static str),
    /// A request the call needed failed; the text is its error.
    Failed(String),
}

impl fmt::Debug for CallEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CallEnd::HungUp => f.write_str("HungUp"),
            CallEnd::Remote(Some(PhoneCallDiscardReason::MigrateConferenceCall(_))) => {
                f.write_str("Remote(Some(MigrateConferenceCall(..)))")
            }
            CallEnd::Remote(reason) => f.debug_tuple("Remote").field(reason).finish(),
            CallEnd::TimedOut => f.write_str("TimedOut"),
            CallEnd::Security(what) => f.debug_tuple("Security").field(what).finish(),
            CallEnd::Failed(error) => f.debug_tuple("Failed").field(error).finish(),
        }
    }
}

/// What [`Call::recv`] returns.
#[derive(Clone)]
#[non_exhaustive]
pub enum CallEvent {
    /// A device of the other side got the call placed from here and rings.
    Ringing,
    /// The other side answered the call placed from here.
    Accepted,
    /// The key is agreed and checked: start the media engine with this.
    Ready(Arc<CallReady>),
    /// A packet from the other side's media engine, for yours. It is encrypted, and the engine checks it.
    Signaling(Vec<u8>),
    /// The call is over.
    Ended(CallEnd),
}

impl fmt::Debug for CallEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CallEvent::Ringing => f.write_str("Ringing"),
            CallEvent::Accepted => f.write_str("Accepted"),
            CallEvent::Ready(ready) => f.debug_tuple("Ready").field(ready).finish(),
            CallEvent::Signaling(data) => write!(f, "Signaling({} bytes)", data.len()),
            CallEvent::Ended(end) => f.debug_tuple("Ended").field(end).finish(),
        }
    }
}

/// What a media engine needs to start, from [`CallEvent::Ready`]. Its `Debug` output leaves the secrets out.
#[derive(Debug)]
#[non_exhaustive]
pub struct CallReady {
    /// The key that encrypts the call.
    pub key: CallKey,
    /// The key's four emoji, for the two people to compare.
    pub emoji: [&'static str; 4],
    /// The protocol version Telegram picked from what both sides support, in the engine's own numbering.
    pub library_versions: Vec<String>,
    /// The servers to connect through.
    pub connections: Vec<CallConnection>,
    /// Whether the two sides may connect directly, which shows each the other's IP address.
    pub p2p_allowed: bool,
    /// More settings for the engine, as JSON.
    pub custom_parameters: Option<String>,
    /// How long the engine may take to connect before the call should be hung up.
    pub connect_timeout: Duration,
    /// How long the engine may go without a packet before the call should be hung up.
    pub packet_timeout: Duration,
}

/// The 256-byte key of a call. Its `Debug` output doesn't show it.
#[derive(Clone)]
pub struct CallKey(pub(super) [u8; 256]);

impl CallKey {
    /// The key itself, for the media engine. Whoever has it can listen in.
    pub fn as_bytes(&self) -> &[u8; 256] {
        &self.0
    }
}

impl fmt::Debug for CallKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CallKey(..)")
    }
}

/// A server a call can go through. Its `Debug` output leaves the tag and the password out.
#[derive(Clone)]
#[non_exhaustive]
pub enum CallConnection {
    /// A STUN or TURN server, as WebRTC uses them.
    #[non_exhaustive]
    Webrtc {
        /// The server's id.
        id: i64,
        /// Its IPv4 address.
        ip: String,
        /// Its IPv6 address; may be empty.
        ipv6: String,
        /// Its port.
        port: u16,
        /// The name to log in with.
        username: String,
        /// The password to log in with.
        password: String,
        /// Whether it relays the call (TURN).
        turn: bool,
        /// Whether it tells a side its public address (STUN).
        stun: bool,
    },
    /// A relay of Telegram's older protocol.
    #[non_exhaustive]
    Reflector {
        /// The relay's id.
        id: i64,
        /// Its IPv4 address.
        ip: String,
        /// Its IPv6 address; may be empty.
        ipv6: String,
        /// Its port.
        port: u16,
        /// The tag that lets this side in.
        peer_tag: Vec<u8>,
        /// Whether it is reached over TCP.
        tcp: bool,
    },
}

impl CallConnection {
    /// `None` for a port that can't be one.
    pub(super) fn parse(raw: base::PhoneConnection) -> Option<CallConnection> {
        Some(match raw {
            base::PhoneConnection::PhoneConnectionWebrtc(c) => {
                let types::PhoneConnectionWebrtc { turn, stun, id, ip, ipv6, port, username, password } = *c;
                let port = u16::try_from(port).ok()?;
                CallConnection::Webrtc { id, ip, ipv6, port, username, password, turn, stun }
            }
            base::PhoneConnection::PhoneConnection(c) => {
                let types::PhoneConnection { tcp, id, ip, ipv6, port, peer_tag } = *c;
                CallConnection::Reflector { id, ip, ipv6, port: u16::try_from(port).ok()?, peer_tag, tcp }
            }
        })
    }
}

impl fmt::Debug for CallConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (name, id, ip, ipv6, port) = match self {
            CallConnection::Webrtc { id, ip, ipv6, port, .. } => ("Webrtc", id, ip, ipv6, port),
            CallConnection::Reflector { id, ip, ipv6, port, .. } => ("Reflector", id, ip, ipv6, port),
        };
        f.debug_struct(name)
            .field("id", id)
            .field("ip", ip)
            .field("ipv6", ipv6)
            .field("port", port)
            .finish_non_exhaustive()
    }
}

/// How requests name a call.
pub(super) fn peer(id: i64, access_hash: i64) -> base::InputPhoneCall {
    base::InputPhoneCall::InputPhoneCall(Box::new(types::InputPhoneCall { id, access_hash }))
}

/// A call's state, shared by its [`Call`]s and the plugin.
pub(super) struct Line {
    pub(super) id: i64,
    access_hash: i64,
    pub(super) user_id: i64,
    pub(super) outgoing: bool,
    pub(super) video: bool,
    /// What the caller of an incoming call committed to; empty for one placed from here.
    pub(super) g_a_hash: Vec<u8>,
    now: Mutex<Now>,
    pub(super) changed: Notify,
}

pub(super) struct Now {
    pub(super) state: CallState,
    /// This side's half of the key, while the other one is awaited. Taken by the first update that brings it, so a
    /// repeated or another version of that update finds none.
    pub(super) half: Option<Half>,
    pub(super) ready: Option<Arc<CallReady>>,
    pub(super) ready_at: Option<Instant>,
    pub(super) events: VecDeque<CallEvent>,
    /// Apart from the events, since it may come before this side is ready.
    signaling: VecDeque<Vec<u8>>,
}

impl Now {
    fn next(&mut self) -> Option<CallEvent> {
        match self.events.pop_front() {
            None if self.state == CallState::Ready => self.signaling.pop_front().map(CallEvent::Signaling),
            event => event,
        }
    }
}

impl Line {
    pub(super) fn placed(call: &types::PhoneCallWaiting, half: Half) -> Line {
        Line {
            id: call.id,
            access_hash: call.access_hash,
            user_id: call.participant_id,
            outgoing: true,
            video: call.video,
            g_a_hash: Vec::new(),
            now: Mutex::new(Line::start(CallState::Calling, Some(half))),
            changed: Notify::new(),
        }
    }

    pub(super) fn incoming(call: types::PhoneCallRequested) -> Line {
        Line {
            id: call.id,
            access_hash: call.access_hash,
            user_id: call.admin_id,
            outgoing: false,
            video: call.video,
            g_a_hash: call.g_a_hash,
            now: Mutex::new(Line::start(CallState::Ringing, None)),
            changed: Notify::new(),
        }
    }

    fn start(state: CallState, half: Option<Half>) -> Now {
        let (events, signaling) = (VecDeque::new(), VecDeque::new());
        Now { state, half, ready: None, ready_at: None, events, signaling }
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, Now> {
        self.now.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn peer(&self) -> base::InputPhoneCall {
        peer(self.id, self.access_hash)
    }

    pub(super) fn signaling(&self, data: Vec<u8>) {
        {
            let mut now = self.lock();
            if now.signaling.len() >= MAX_SIGNALING {
                return;
            }
            now.signaling.push_back(data);
        }
        self.changed.notify_one();
    }

    /// Ends the call and forgets its secrets, if it is `only` in that state when one is given. `None` when it wasn't
    /// or had ended before, else how long it was ready.
    pub(super) fn end(&self, only: Option<&CallState>, end: CallEnd) -> Option<Duration> {
        let ready_for = {
            let mut now = self.lock();
            if matches!(now.state, CallState::Ended(_)) || only.is_some_and(|only| now.state != *only) {
                return None;
            }
            now.state = CallState::Ended(end.clone());
            (now.half, now.ready) = (None, None);
            now.signaling.clear();
            // Unread, it still holds the key, and would have the app start its engine for a call that is over.
            now.events.retain(|event| !matches!(event, CallEvent::Ready(_)));
            now.events.push_back(CallEvent::Ended(end));
            now.ready_at.map_or(Duration::ZERO, |at| at.elapsed())
        };
        self.changed.notify_one();
        Some(ready_for)
    }
}
