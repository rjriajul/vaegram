use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::Duration;

use crate::errors::Error;

/// Decides whether a request that failed is sent again, and after how long. It's asked after every failure of
/// `Client::invoke` and of file parts; what it answers with `ControlFlow::Continue(wait)` is slept, and the request
/// goes out again. Only a part of a large file that Telegram refuses for its quota goes again as soon as there may
/// be room, so it may be refused several times within `wait`: that counts as one failure, and as `wait` slept. Lost
/// connections need no policy: they are reconnected and the waiting requests sent again on
/// their own. When it hands an error over, a file part still goes again on its own unless
/// [`retries_file_parts`](Self::retries_file_parts) says no: twice more after a timeout, each time on a fresh
/// connection, and, for a part not from a CDN, up to six times after a server error (a 500 or a negative code), after
/// pauses of 1, 2, 4, 8, 16 and 32 s, so one such error doesn't fail a whole transfer. Under the same setting, and
/// without asking the policy, a transfer's connection that timed out opening is dialed twice more at once, and a
/// transfer that has no connection because its data center (not a CDN) refused them or couldn't be reached dials
/// again after 1 and 2 s.
///
/// Apart from those, the policy alone bounds the retries: nothing else stops a request that keeps failing, so a
/// policy that always answers `Continue` retries it for ever. A retry doesn't take new tokens from the client's rate
/// limiter, which counted the request once.
///
/// `Error::Timeout`, `Error::Disconnected` and a 500 such as `INTERDC_1_CALL_ERROR` don't say whether Telegram ran
/// the request: it may have, and only the answer was lost. A retry sends the same bytes, a file
/// part's read from the file again, so a request with a `random_id` (sending a message) is recognised and not run twice;
/// one without may be. When the first send did go
/// through, the retry can fail with `RANDOM_ID_DUPLICATE`: the message is in the chat, and only the answer that
/// describes it is lost. The Bot API has no `random_id`: a client in Bot API mode may post a message twice on any
/// retry after such an error.
pub trait RetryPolicy: Send + Sync + 'static {
    /// `Continue(wait)` sleeps `wait` and sends the request again; `Break(())` hands the error to the caller.
    fn should_retry(&self, ctx: &RetryContext<'_>) -> ControlFlow<(), Duration>;

    /// Whether a file part this policy hands a timeout or a server error over for still goes again on its own, as
    /// the trait's docs say. `true` unless a policy says otherwise; [`NoRetries`] says `false`.
    fn retries_file_parts(&self) -> bool {
        true
    }
}

/// What a [`RetryPolicy`] is told about a failure.
#[non_exhaustive]
#[derive(Debug, Clone, Copy)]
pub struct RetryContext<'a> {
    /// The TL name of the request, such as `messages.sendMessage`. The wrappers vaegram adds itself, for a business
    /// connection say, don't change it; a wrapper passed to `Client::invoke` gives its own name.
    pub request: &'static str,
    /// The error the request failed with.
    pub error: &'a Error,
    /// How many times the policy has been asked about this request, this time included: 1 after the first failure.
    /// A file part's own retries after timeouts and server errors count too.
    pub fail_count: u32,
    /// How many of those failures were FLOOD_WAITs (those with a [`flood_wait`](Self::flood_wait)), this one
    /// included if it is one.
    pub flood_count: u32,
    /// How long the request has slept between its sends so far: the waits the policy asked for and, for a file
    /// part, the pauses after server errors.
    pub slept_so_far: Duration,
    /// How long Telegram says to wait, if the error is a FLOOD_WAIT or something like it, at least a second. File
    /// parts from a CDN get at most a minute of it. A SLOWMODE_WAIT counts too;
    /// [`slow_mode_wait`](Self::slow_mode_wait) tells it apart.
    pub flood_wait: Option<Duration>,
    /// Whether the request is one part of an upload or download: thousands go out for one big file, and one that
    /// gives up fails the whole transfer. Not for a part from a CDN, which the file's own DC serves when it fails.
    pub file_part: bool,
    // The request goes over the Bot API, where a `random_id` doesn't keep a resend from posting twice.
    pub(crate) bot_api: bool,
}

impl RetryContext<'_> {
    /// How long a chat's slow mode still holds this account back (`SLOWMODE_WAIT_X`); `None` for any other error,
    /// a FLOOD_WAIT included. The same wait is in [`flood_wait`](Self::flood_wait), which covers every error that
    /// asks to wait, so check this one first to treat slow mode differently: it's the setting of one chat, and
    /// calls to other chats aren't held back by it.
    pub fn slow_mode_wait(&self) -> Option<Duration> {
        self.flood_wait.filter(|_| self.error.is("SLOWMODE_WAIT"))
    }
}

// AutoSleep sleeps off this many times its `tries` for one file part: 20 tries a part with the default 5.
const PART_TRIES_PER_TRY: usize = 4;
// What AutoSleep waits before each time it sends a message again after an INTERDC error.
const INTERDC_PAUSES: [Duration; 3] = [Duration::from_secs(1), Duration::from_secs(2), Duration::from_secs(4)];
// The requests it does that for: message sends with a `random_id`, which Telegram doesn't run twice.
const MESSAGE_SENDS: [&str; 6] = [
    "messages.sendMessage",
    "messages.sendMedia",
    "messages.sendMultiMedia",
    "messages.forwardMessages",
    "messages.sendInlineBotResult",
    "ephemeral.sendMessage",
];

/// Sleeps off FLOOD_WAITs of up to `threshold`, at most `tries` of them per request (four times that for a file part,
/// one of thousands in a transfer that fails with it). Only FLOOD_WAITs use up the tries: a part's own retries after
/// server errors and timeouts don't. A SLOWMODE_WAIT is slept off like a FLOOD_WAIT.
///
/// A message send that fails with a 500 `INTERDC_*` error, trouble between Telegram's own data centers, goes again up
/// to three times, after pauses of 1, 2 and 4 s, whatever `threshold` and `tries` are. That holds for
/// `messages.sendMessage`, `sendMedia`, `sendMultiMedia`, `forwardMessages` and `sendInlineBotResult` and for
/// `ephemeral.sendMessage`, through a business connection too, but not for one put in a wrapper by hand and passed to
/// `Client::invoke`. Their `random_id` keeps Telegram from sending the message twice; if an earlier try did go
/// through, the next can fail with `RANDOM_ID_DUPLICATE`. A client in Bot API mode never sends a message again for
/// this error, as the Bot API has no `random_id` and would post it twice.
///
/// Everything else goes to the caller. This is what a client does unless it's given another policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoSleep {
    /// The longest wait slept off; longer ones go to the caller. `Duration::ZERO` hands every one over.
    pub threshold: Duration,
    /// How many FLOOD_WAITs one request sleeps off, four times that for a file part; 0 hands every one over.
    pub tries: usize,
}

impl Default for AutoSleep {
    fn default() -> Self {
        AutoSleep { threshold: Duration::from_secs(60), tries: 5 }
    }
}

impl AutoSleep {
    /// Same as `Default`: sleeps off waits of up to a minute, five times per request.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the longest wait slept off; longer ones go to the caller. `Duration::ZERO` hands every one over.
    #[must_use]
    pub fn threshold(mut self, threshold: Duration) -> Self {
        self.threshold = threshold;
        self
    }

    /// Sets how many FLOOD_WAITs one request sleeps off, four times that for a file part; 0 hands every one over.
    #[must_use]
    pub fn tries(mut self, tries: usize) -> Self {
        self.tries = tries;
        self
    }
}

impl RetryPolicy for AutoSleep {
    fn should_retry(&self, ctx: &RetryContext<'_>) -> ControlFlow<(), Duration> {
        let interdc = ctx.error.rpc().is_some_and(|e| e.code == 500 && e.name.starts_with("INTERDC_"));
        if interdc && !ctx.bot_api && MESSAGE_SENDS.contains(&ctx.request) {
            // This policy retries nothing but these and FLOOD_WAITs, so the failures that weren't floods were these.
            let before = ctx.fail_count.saturating_sub(ctx.flood_count).saturating_sub(1);
            return match INTERDC_PAUSES.get(before as usize) {
                Some(&pause) => ControlFlow::Continue(pause),
                None => ControlFlow::Break(()),
            };
        }
        let tries = if ctx.file_part { self.tries.saturating_mul(PART_TRIES_PER_TRY) } else { self.tries };
        match ctx.flood_wait {
            Some(wait) if wait <= self.threshold && ctx.flood_count as usize <= tries => ControlFlow::Continue(wait),
            _ => ControlFlow::Break(()),
        }
    }
}

/// What a request went through before a policy is asked about its latest failure, as the code sending it counts.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Tally {
    pub(crate) failures: u32,
    pub(crate) floods: u32,
    pub(crate) slept: Duration,
}

impl Tally {
    /// Counts one more failure: `error`.
    pub(crate) fn failed(&mut self, error: &Error) {
        self.failures += 1;
        if error.flood_wait().is_some() {
            self.floods += 1;
        }
    }
}

/// Never retries: every failure, FLOOD_WAITs included, goes to the caller, and a file part that fails isn't sent
/// again on its own either, so one timeout or server error fails its transfer.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoRetries;

impl RetryPolicy for NoRetries {
    fn should_retry(&self, _: &RetryContext<'_>) -> ControlFlow<(), Duration> {
        ControlFlow::Break(())
    }

    fn retries_file_parts(&self) -> bool {
        false
    }
}

/// A client's retry policy, as `Options` holds it.
#[derive(Clone)]
pub struct Retry(pub Arc<dyn RetryPolicy>);

impl Retry {
    /// Wraps `policy` to be shared by every request of a client.
    pub fn new(policy: impl RetryPolicy) -> Retry {
        Retry(Arc::new(policy))
    }
}

impl Default for Retry {
    fn default() -> Self {
        Retry::new(AutoSleep::default())
    }
}

impl std::fmt::Debug for Retry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Retry")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::RpcError;

    fn ask(policy: &impl RetryPolicy, flood_wait: Option<u64>, fail_count: u32) -> ControlFlow<(), Duration> {
        ask_about(policy, flood_wait, fail_count, false)
    }

    fn ask_about(
        policy: &impl RetryPolicy,
        flood_wait: Option<u64>,
        fail_count: u32,
        file_part: bool,
    ) -> ControlFlow<(), Duration> {
        let error = Error::Rpc(RpcError::parse(420, "FLOOD_WAIT_1"));
        let flood_wait = flood_wait.map(Duration::from_secs);
        let slept_so_far = Duration::ZERO;
        let ctx = RetryContext {
            request: "x.y",
            error: &error,
            fail_count,
            flood_count: fail_count,
            slept_so_far,
            flood_wait,
            file_part,
            bot_api: false,
        };
        policy.should_retry(&ctx)
    }

    #[test]
    fn auto_sleep_follows_its_threshold_and_tries() {
        let policy = AutoSleep { threshold: Duration::from_secs(10), tries: 2 };
        let sleep = |secs| ControlFlow::Continue(Duration::from_secs(secs));
        assert_eq!(ask(&policy, Some(10), 1), sleep(10));
        assert_eq!(ask(&policy, Some(3), 2), sleep(3));
        assert_eq!(ask(&policy, Some(3), 3), ControlFlow::Break(()), "a third retry is over the tries");
        assert_eq!(ask(&policy, Some(11), 1), ControlFlow::Break(()), "a wait over the threshold");
        assert_eq!(ask(&policy, None, 1), ControlFlow::Break(()), "not a flood wait");
        assert_eq!(ask(&AutoSleep { tries: 0, ..policy }, Some(1), 1), ControlFlow::Break(()));
        assert_eq!(ask(&AutoSleep { threshold: Duration::ZERO, ..policy }, Some(1), 1), ControlFlow::Break(()));
        assert_eq!(AutoSleep::default(), AutoSleep { threshold: Duration::from_secs(60), tries: 5 });
    }

    fn context(error: &Error, fail_count: u32, flood_count: u32) -> RetryContext<'_> {
        RetryContext {
            request: "x.y",
            error,
            fail_count,
            flood_count,
            slept_so_far: Duration::ZERO,
            flood_wait: error.flood_wait(),
            file_part: false,
            bot_api: false,
        }
    }

    #[test]
    fn auto_sleep_sends_a_message_again_three_times_after_an_interdc_error() {
        let policy = AutoSleep::new().tries(0).threshold(Duration::ZERO);
        let sleep = |secs| ControlFlow::Continue(Duration::from_secs(secs));
        let ask = |request, error: &Error, fail_count, flood_count| {
            policy.should_retry(&RetryContext { request, ..context(error, fail_count, flood_count) })
        };
        let error = Error::Rpc(RpcError::parse(500, "INTERDC_1_CALL_RICH_ERROR"));
        for request in MESSAGE_SENDS {
            let asked = [1, 2, 3, 4].map(|n| ask(request, &error, n, 0));
            assert_eq!(asked, [sleep(1), sleep(2), sleep(4), ControlFlow::Break(())], "{request}");
        }
        // Floods slept off before it don't use up its tries.
        assert_eq!(ask("messages.sendMessage", &error, 6, 5), sleep(1));
        let others = [
            "messages.createForumTopic",
            "channels.createChannel",
            "payments.sendStarsForm",
            "stories.sendStory",
            "upload.getCdnFile",
        ];
        for request in others {
            assert_eq!(ask(request, &error, 1, 0), ControlFlow::Break(()), "{request}");
        }
        for (code, name) in [(500, "INTERNAL"), (400, "INTERDC_1_CALL_ERROR")] {
            let error = Error::Rpc(RpcError::parse(code, name));
            assert_eq!(ask("messages.sendMessage", &error, 1, 0), ControlFlow::Break(()), "{code} {name}");
        }
    }

    #[test]
    fn slow_mode_is_told_apart_from_other_waits() {
        let waits = |code, message| {
            let error = Error::Rpc(RpcError::parse(code, message));
            let ctx = context(&error, 1, 1);
            (ctx.slow_mode_wait(), ctx.flood_wait)
        };
        let ten = Some(Duration::from_secs(10));
        assert_eq!(waits(420, "SLOWMODE_WAIT_10"), (ten, ten));
        assert_eq!(waits(420, "FLOOD_WAIT_10"), (None, ten));
        assert_eq!(waits(420, "FLOOD_PREMIUM_WAIT_10"), (None, ten));
        assert_eq!(waits(400, "PEER_ID_INVALID"), (None, None));
        // The default policy still sleeps slow mode off.
        let error = Error::Rpc(RpcError::parse(420, "SLOWMODE_WAIT_10"));
        let asked = AutoSleep::new().should_retry(&context(&error, 1, 1));
        assert_eq!(asked, ControlFlow::Continue(Duration::from_secs(10)));
    }

    #[test]
    fn no_retries_never_retries() {
        assert_eq!(ask(&NoRetries, Some(1), 1), ControlFlow::Break(()));
    }

    #[test]
    fn auto_sleep_new_keeps_the_defaults_a_setter_leaves_alone() {
        let patient = AutoSleep::new().threshold(Duration::from_secs(300));
        assert_eq!(patient.tries, 5);
        assert_eq!(ask(&patient, Some(200), 1), ControlFlow::Continue(Duration::from_secs(200)));
        assert_eq!(ask(&AutoSleep::new().tries(0), Some(1), 1), ControlFlow::Break(()));
    }

    #[test]
    fn auto_sleep_gives_a_file_part_four_times_the_tries() {
        let policy = AutoSleep::new();
        assert_eq!(ask_about(&policy, Some(3), 6, false), ControlFlow::Break(()), "a 6th wait for a request");
        assert_eq!(ask_about(&policy, Some(3), 20, true), ControlFlow::Continue(Duration::from_secs(3)));
        assert_eq!(ask_about(&policy, Some(3), 21, true), ControlFlow::Break(()), "a 21st wait is over the tries");
        assert_eq!(ask_about(&policy, Some(61), 1, true), ControlFlow::Break(()), "a wait over the threshold");
        assert_eq!(ask_about(&AutoSleep::new().tries(0), Some(1), 1, true), ControlFlow::Break(()));
    }
}
