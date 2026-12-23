use std::sync::Arc;

use super::SkipReason;
use crate::errors::Error;
use crate::handlers::{HandlerError, UpdateKind};

/// Something the client noticed that no request returns: reconnects, dropped packets, updates it couldn't parse
/// or deliver, failed handlers and storage calls. Receive them with [`Client::on_event`](crate::Client::on_event).
///
/// Errors are behind an [`Arc`], so an event clones cheaply, for example to send it to several channels.
#[derive(Debug, Clone)]
#[non_exhaustive]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub enum ClientEvent {
    /// A connection to `dc` came back after `attempt` tries. When it's the main connection, updates missed
    /// meanwhile are being fetched.
    ///
    /// The listener gets this as part of the connection coming back, and a [`disconnect`](crate::Client::disconnect)
    /// on another thread waits until the listener returns, for 5 seconds at most. So the listener shouldn't block
    /// waiting for a disconnect running elsewhere, which holds that disconnect up to then; calling `disconnect` from
    /// the listener itself is fine.
    #[non_exhaustive]
    Reconnected {
        /// Id of the data center whose connection came back; file-transfer connections report theirs too.
        dc: i32,
        /// How many connection attempts it took, counting the one that worked; 1 means the first try.
        attempt: u32,
    },
    /// A file-transfer connection to `dc` couldn't be opened. The transfer goes on over the connections that did;
    /// only when none did does it fail, with one of the errors.
    #[non_exhaustive]
    ConnectFailed {
        /// Id of the data center the connection was for.
        dc: i32,
        /// Why it couldn't be opened.
        #[cfg_attr(feature = "serde", serde(serialize_with = "serialize_display"))]
        error: Arc<Error>,
    },
    /// A packet from Telegram, or one message of a container, was thrown away unread. After
    /// `"failed decryption or the MTProto checks"` the connection is closed and dialed again; after any other reason
    /// it carries on.
    #[non_exhaustive]
    PacketDropped {
        /// Why: `"failed decryption or the MTProto checks"`, `"shorter than an encrypted message's header"`,
        /// `"msg_id seen before, even or outside the time window"` (the replay check; Telegram can also send a
        /// message again that was already taken in), `"bad msg_container"`, `"msg_container holds a newer msg_id"`
        /// or `"bad gzip_packed"`.
        reason: &'static str,
    },
    /// An update Telegram pushed couldn't be deserialized and was skipped. An unknown constructor is reported as
    /// [`UnknownConstructor`](Self::UnknownConstructor) instead. For an update the Bot API sent, which has no TL
    /// constructor, `constructor_id` is 0 and `len` is the length of the update re-serialized as JSON, not the bytes
    /// Telegram sent.
    #[non_exhaustive]
    UpdateParseFailed {
        /// TL constructor id at the start of the update, or 0 when it's shorter than 4 bytes, or 0 for a Bot API
        /// update.
        constructor_id: u32,
        /// Length of the update in bytes; for a Bot API update, its re-serialized JSON's length.
        len: usize,
    },
    /// A media object in a message couldn't be read and became `Media::Unknown`: a widget whose HTML is over 1 MiB
    /// or isn't UTF-8 once inflated.
    #[non_exhaustive]
    MediaParseFailed {
        /// TL constructor id of the media.
        constructor_id: u32,
        /// Why: `"widget payload isn't valid zlib data"`, `"widget HTML is over 1 MiB"` or `"widget HTML isn't UTF-8"`.
        reason: &'static str,
    },
    /// An update Telegram pushed holds a TL constructor this build's schema doesn't know, usually from a newer
    /// layer, and was skipped.
    #[non_exhaustive]
    UnknownConstructor {
        /// The unknown constructor id; it can sit anywhere inside the update, not only at its start.
        id: u32,
    },
    /// A handler or lifecycle hook returned `Err` and no [`on_error`](crate::Client::on_error) handler is set. Also
    /// sent, with `on_error` set, for a handler [`stop_with_timeout`](crate::Client::stop_with_timeout) cancelled
    /// that `on_error` didn't finish reporting in time.
    #[non_exhaustive]
    HandlerFailed {
        /// The error, with the route it came from and the chat, message, user and query of the update.
        #[cfg_attr(feature = "serde", serde(serialize_with = "serialize_debug"))]
        error: Arc<HandlerError>,
    },
    /// A handler, its filter, a raw handler or a lifecycle hook panicked. The panic is caught where it happened, so
    /// update delivery carries on: a panicking handler stops the later groups for its update as an `Err` does, a
    /// panicking filter counts as not matching, an [`ordered`] chat moves on to its next update and the handler's
    /// [`max_concurrent_handlers`] slot is given back. [`on_error`](crate::Client::on_error) doesn't receive
    /// panics, and the process's panic hook has already printed the panic by the time this is sent.
    ///
    /// [`ordered`]: crate::ClientBuilder::ordered
    /// [`max_concurrent_handlers`]: crate::ClientBuilder::max_concurrent_handlers
    #[non_exhaustive]
    HandlerPanicked {
        /// The route of the handler that panicked, as in [`HandlerError::kind`].
        #[cfg_attr(feature = "serde", serde(serialize_with = "serialize_debug"))]
        kind: UpdateKind,
        /// Bot-API style id of the update's chat, as in [`HandlerError::chat_id`].
        chat_id: Option<i64>,
        /// The panic's message when it is a `&str` or a `String`, as `panic!`, `unwrap` and `expect` give.
        message: Option<String>,
    },
    /// Fetching missed updates (`updates.getDifference` or `updates.getChannelDifference`) failed. Updates it gave
    /// up on, if any, follow as [`UpdatesSkipped`](Self::UpdatesSkipped). In Bot API mode it also reports that
    /// another `getUpdates` of the same bot ended this one (409), or that three polls in a row failed, once while
    /// that lasts.
    #[non_exhaustive]
    DifferenceFailed {
        /// The error the fetch returned.
        #[cfg_attr(feature = "serde", serde(serialize_with = "serialize_display"))]
        error: Arc<Error>,
    },
    /// Writing to the file given to `ClientBuilder::record` failed; the message is missing from the recording.
    #[non_exhaustive]
    RecordingFailed {
        /// The I/O error from the recording file.
        #[cfg_attr(feature = "serde", serde(serialize_with = "serialize_display"))]
        error: Arc<std::io::Error>,
    },
    /// A call to the storage engine failed and `error` says which. The client carries on: a lookup falls back to
    /// asking Telegram, and a save that failed is tried again with the next one. This can fire on the engine's own
    /// thread.
    #[non_exhaustive]
    StorageFailed {
        /// The engine's error; its message names the call that failed.
        #[cfg_attr(feature = "serde", serde(serialize_with = "serialize_display"))]
        error: Arc<std::io::Error>,
    },
    /// The handlers fell behind and `count` batches of updates didn't fit in the queue. Updates that move pts or
    /// qts are fetched again; `unrecoverable` of the batches also held others (callback queries, typing, ...) that
    /// are gone. With [`ordered`](crate::ClientBuilder::ordered) and
    /// [`max_concurrent_handlers`](crate::ClientBuilder::max_concurrent_handlers), an update that would wait behind
    /// its chat's running handler is dropped too when 1024 of its chat's, or 4096 over every chat, already wait so,
    /// and is counted in both: no fetch brings it back.
    /// More `max_concurrent_handlers` or faster handlers keep it at 0.
    #[non_exhaustive]
    UpdatesDropped {
        /// Batches dropped since the last report.
        count: u32,
        /// How many of those batches held updates a fetch can't bring back. Never more than `count`.
        unrecoverable: u32,
    },
    /// The updates with pts `from..to` of a channel (`chat_id`) or of the account (`None`) will never be
    /// delivered. `from == to` when the fetch stopped before Telegram said how many there were, or when there was
    /// nothing to fetch from ([`SkipReason::NoPts`]: no fetch was made). A report for the account also stands for
    /// its qts updates (participant changes, join requests, a bot being stopped, ...), whose own numbers it doesn't
    /// give: `from..to` are pts. Of those, the ones held behind a missing one went out past it. The ones dropped
    /// because too many were held stay ahead of the stored qts, so a fetch still brings them: the account's updates
    /// are fetched again for them a few seconds later, and again after each fetch given up on, until one reads them,
    /// or at the next start with [`catch_up`](crate::ClientBuilder::catch_up).
    #[non_exhaustive]
    UpdatesSkipped {
        /// Bot-API style id of the channel (`-100…`), or `None` for the account's own message box (private chats
        /// and basic groups).
        chat_id: Option<i64>,
        /// Start of the gap: the last pts the client had, or 0 when it had none ([`SkipReason::NoPts`]).
        from: i32,
        /// End of the gap: the pts the next delivered update builds on. Equal to `from` when it isn't known.
        to: i32,
        /// Why the updates were given up on.
        reason: SkipReason,
    },
}

/// These let tests, mocks and tools build events, since the enum can't be built outside the crate and waiting for the
/// client to notice one isn't practical there.
impl ClientEvent {
    /// Builds [`ClientEvent::Reconnected`] for `dc` after `attempt` tries.
    pub fn reconnected(dc: i32, attempt: u32) -> Self {
        ClientEvent::Reconnected { dc, attempt }
    }

    /// Builds [`ClientEvent::ConnectFailed`] for `dc` with the reason in `error`.
    pub fn connect_failed(dc: i32, error: Error) -> Self {
        ClientEvent::ConnectFailed { dc, error: Arc::new(error) }
    }

    /// Builds [`ClientEvent::PacketDropped`] with `reason` as the cause.
    pub fn packet_dropped(reason: &'static str) -> Self {
        ClientEvent::PacketDropped { reason }
    }

    /// Builds [`ClientEvent::UpdateParseFailed`] for the update of `len` bytes with constructor `constructor_id`.
    pub fn update_parse_failed(constructor_id: u32, len: usize) -> Self {
        ClientEvent::UpdateParseFailed { constructor_id, len }
    }

    /// Builds [`ClientEvent::MediaParseFailed`] for the media constructor `constructor_id` with `reason` as the cause.
    pub fn media_parse_failed(constructor_id: u32, reason: &'static str) -> Self {
        ClientEvent::MediaParseFailed { constructor_id, reason }
    }

    /// Builds [`ClientEvent::UnknownConstructor`] for the unknown constructor `id`.
    pub fn unknown_constructor(id: u32) -> Self {
        ClientEvent::UnknownConstructor { id }
    }

    /// Builds [`ClientEvent::HandlerFailed`] with `error` as the handler's failure.
    pub fn handler_failed(error: HandlerError) -> Self {
        ClientEvent::HandlerFailed { error: Arc::new(error) }
    }

    /// Builds [`ClientEvent::HandlerPanicked`] for a handler of `kind` on `chat_id`, with `message` as the panic text.
    pub fn handler_panicked(kind: UpdateKind, chat_id: Option<i64>, message: Option<String>) -> Self {
        ClientEvent::HandlerPanicked { kind, chat_id, message }
    }

    /// Builds [`ClientEvent::DifferenceFailed`] with `error` as the fetch's failure.
    pub fn difference_failed(error: Error) -> Self {
        ClientEvent::DifferenceFailed { error: Arc::new(error) }
    }

    /// Builds [`ClientEvent::RecordingFailed`] with `error` as the recording file's failure.
    pub fn recording_failed(error: std::io::Error) -> Self {
        ClientEvent::RecordingFailed { error: Arc::new(error) }
    }

    /// Builds [`ClientEvent::StorageFailed`] with `error` as the storage engine's failure.
    pub fn storage_failed(error: std::io::Error) -> Self {
        ClientEvent::StorageFailed { error: Arc::new(error) }
    }

    /// Builds [`ClientEvent::UpdatesDropped`] for `count` dropped batches, `unrecoverable` of them past recovery.
    pub fn updates_dropped(count: u32, unrecoverable: u32) -> Self {
        ClientEvent::UpdatesDropped { count, unrecoverable }
    }

    /// Builds [`ClientEvent::UpdatesSkipped`] for the `reason` the `from..to` updates of `chat_id` were given up on.
    pub fn updates_skipped(chat_id: Option<i64>, from: i32, to: i32, reason: SkipReason) -> Self {
        ClientEvent::UpdatesSkipped { chat_id, from, to, reason }
    }
}

// Errors and the handler route have no serde form of their own; they go out as text.
#[cfg(feature = "serde")]
fn serialize_display<T, S>(value: &T, serializer: S) -> std::result::Result<S::Ok, S::Error>
where
    T: std::fmt::Display + ?Sized,
    S: serde::Serializer,
{
    serializer.collect_str(value)
}

#[cfg(feature = "serde")]
fn serialize_debug<T, S>(value: &T, serializer: S) -> std::result::Result<S::Ok, S::Error>
where
    T: std::fmt::Debug + ?Sized,
    S: serde::Serializer,
{
    serializer.collect_str(&format_args!("{value:?}"))
}
