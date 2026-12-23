/// The slow mode that holds the account back in a supergroup.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct SlowMode {
    /// Seconds to wait between two messages.
    pub delay: i32,
    /// Unix time the account may send its next message. `None`, or a time already past, means it can send now.
    pub next_send_date: Option<i32>,
}
