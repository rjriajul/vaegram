//! Albums: Telegram sends the photos of one album as separate messages, and [`Albums`] hands them to one handler
//! together.
//!
//! ```no_run
//! use vaegram::plugins::{Album, Albums};
//! use vaegram::prelude::*;
//!
//! # fn f(client: &Client) -> Result<()> {
//! client.plugin(Albums::new(|album: Album| async move {
//!     let count = album.messages().len();
//!     let caption = album.caption().unwrap_or("no caption");
//!     album.reply(format!("{count} files: {caption}")).await
//! }))?;
//! # Ok(()) }
//! ```
//!
//! Telegram never says how many parts an album has. The handler runs once no new part came for 500 ms
//! ([`Albums::wait`] changes it), or at once with the tenth part, the most an album holds. A part that comes later
//! than that starts a new album, so the handler runs again with the rest.
//!
//! - It takes new messages and new business messages. The bot's other handlers don't get the parts, unless
//!   [`Albums::also_pass`] is set. A part that `ask`, `listen` or a conversation took is missing from the album, and
//!   so is one that another plugin's middleware kept, whichever was installed first.
//! - Albums run beside the other handlers: [`max_concurrent_handlers`](crate::ClientBuilder::max_concurrent_handlers)
//!   doesn't count them, and with [`ordered`](crate::ClientBuilder::ordered) a chat's next message doesn't wait for
//!   its album. The parts themselves do need a free slot of the cap to be collected: when slow handlers hold every
//!   slot for longer than the wait, the album arrives split in two. Raise [`Albums::wait`] on a bot with a low cap.
//! - An `Err` or a panic of the handler goes where those of a message handler go, with the ids of the first part.
//! - Waiting albums live in memory, 1000 at most; past that the oldest is handed over early. When `run` stops, it
//!   hands over those still waiting and waits for their handlers, up to the deadline of
//!   [`stop_with_timeout`](crate::Client::stop_with_timeout), or for 5 seconds when the connection was lost for good.
//!   A process killed before that loses them.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::task::JoinSet;
use tokio::time::Instant;

use super::{Plugin, Setup};
use crate::Client;
use crate::dispatcher::router::run_reported_about;
use crate::errors::{Error, Result};
use crate::filters;
use crate::handlers::{Callback, HandlerError, Router, UpdateKind, callback};
use crate::methods::SendMessage;
use crate::types::{Chat, Message, Text, User};

/// The most messages Telegram puts in one album.
const MAX_PARTS: usize = 10;
/// How many albums may wait for more parts; past it, the oldest is handed over early.
const MAX_WAITING: usize = 1000;
/// The longest [`Albums::wait`] takes: every album is held up this long.
const MAX_WAIT: Duration = Duration::from_secs(60);
/// How long past the deadline of `stop_with_timeout` a stopping client waits for `on_error` to take the reports of
/// the handlers it cancelled.
const REPORT_GRACE: Duration = Duration::from_secs(5);

/// The messages of one album, as the handler of [`Albums`] gets them.
#[derive(Clone, Debug)]
pub struct Album {
    // Never empty: an album starts with a message.
    messages: Vec<Message>,
}

impl Album {
    /// The album's messages, in the order of their ids. There is always at least one.
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// The caption: the first one found, since Telegram apps put an album's caption on one of its messages. `None`
    /// when no message has one.
    pub fn caption(&self) -> Option<&str> {
        self.messages.iter().find_map(Message::caption)
    }

    /// The chat the album was sent to.
    pub fn chat(&self) -> &Chat {
        &self.first().chat
    }

    /// The user who sent the album. `None` for channel posts and for albums sent on behalf of a chat.
    pub fn sender(&self) -> Option<&User> {
        self.first().from_user.as_deref()
    }

    /// The client that received the album.
    pub fn client(&self) -> &Client {
        self.first().client()
    }

    /// Sends `text` to the album's chat as a reply to its first message, as [`Message::reply`] does.
    pub fn reply(&self, text: impl Into<Text>) -> SendMessage<'_> {
        self.first().reply(text)
    }

    fn first(&self) -> &Message {
        &self.messages[0]
    }
}

/// The plugin that collects the messages of an album and hands them to one handler, once no new part came for
/// [`wait`](Self::wait) or at once with the tenth. A part that comes later starts a new album.
///
/// ```no_run
/// use vaegram::plugins::{Album, Albums};
/// use vaegram::prelude::*;
///
/// # fn f(client: &Client) -> Result<()> {
/// client.plugin(Albums::new(|album: Album| async move { album.reply("Got the album").await }))?;
/// # Ok(()) }
/// ```
#[must_use = "add it to a bot with client.plugin(..)"]
pub struct Albums {
    handler: Callback<Album>,
    wait: Duration,
    also_pass: bool,
}

impl fmt::Debug for Albums {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Albums").field("wait", &self.wait).field("also_pass", &self.also_pass).finish_non_exhaustive()
    }
}

impl Albums {
    /// Runs `handler` for every album the bot gets. What the handler returns in `Ok` is dropped, so it can end with
    /// `album.reply(..).await`.
    pub fn new<F, Fut, R>(handler: F) -> Self
    where
        F: Fn(Album) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R>> + Send + 'static,
    {
        Albums { handler: callback(handler), wait: Duration::from_millis(500), also_pass: false }
    }

    /// How long no new part may come before the album counts as whole: 500 ms unless set, and at most a minute. Make
    /// it longer when albums arrive split in two.
    pub fn wait(mut self, wait: Duration) -> Self {
        self.wait = wait;
        self
    }

    /// Lets the bot's other handlers get each message of an album too, as it comes.
    pub fn also_pass(mut self) -> Self {
        self.also_pass = true;
        self
    }
}

impl Plugin for Albums {
    fn name(&self) -> &str {
        "albums"
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        if self.wait.is_zero() || self.wait > MAX_WAIT {
            return Err(Error::InvalidArgument("set the wait of Albums to more than zero and at most a minute"));
        }
        let shared = Arc::new(Shared { handler: self.handler, wait: self.wait, state: Mutex::default() });
        // A router, so every plugin's middleware runs before a part is collected, also of those installed later.
        let mut router = Router::new();
        let (messages, business) = (shared.clone(), shared.clone());
        router.on_message(filters::media_group(), move |message| {
            messages.add(UpdateKind::Message, message);
            async { Ok(()) }
        });
        router.on_business_message(filters::media_group(), move |message| {
            business.add(UpdateKind::BusinessMessage, message);
            async { Ok(()) }
        });
        let included = setup.include_router(router);
        if !self.also_pass {
            included.stop();
        }
        setup.on_stop(move |client| {
            let shared = shared.clone();
            async move {
                shared.finish(&client).await;
                Ok(())
            }
        });
        Ok(())
    }
}

/// What tells albums apart: the kind of update they came in, the chat, and Telegram's id of the album.
type Key = (UpdateKind, i64, i64);

struct Shared {
    handler: Callback<Album>,
    wait: Duration,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The one started first is at the front.
    waiting: VecDeque<Waiting>,
    next_id: u64,
    running: Running,
}

/// An album that may get more parts.
struct Waiting {
    // A late part starts an album with the same key, which the timer of the one before must leave alone.
    id: u64,
    key: Key,
    /// In the order of their ids.
    parts: Vec<Message>,
    due: Instant,
}

/// The album handlers running, for `finish` to wait for. Dropped, they go on running.
#[derive(Default)]
struct Running(JoinSet<()>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.detach_all();
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Puts a part in its album and returns at once: the wait is on a task of its own, not in the message's.
    fn add(self: &Arc<Self>, kind: UpdateKind, message: Message) {
        let Some(group) = message.media_group_id else { return };
        let key = (kind, message.chat.id, group);
        let due = Instant::now() + self.wait;
        let mut state = self.lock();
        // From the back: the parts of an album come close together, so theirs is most likely the newest.
        if let Some(at) = state.waiting.iter().rposition(|album| album.key == key) {
            let album = &mut state.waiting[at];
            album.due = due;
            // A message that came twice is in there already.
            if let Err(place) = album.parts.binary_search_by_key(&message.id, |part| part.id) {
                album.parts.insert(place, message);
            }
            if album.parts.len() >= MAX_PARTS {
                if let Some(whole) = state.waiting.remove(at) {
                    self.hand_over(&mut state, whole);
                }
            }
            return;
        }
        if state.waiting.len() >= MAX_WAITING {
            if let Some(oldest) = state.waiting.pop_front() {
                self.hand_over(&mut state, oldest);
            }
        }
        let id = state.next_id;
        state.next_id += 1;
        state.waiting.push_back(Waiting { id, key, parts: vec![message], due });
        drop(state);
        let shared = self.clone();
        tokio::spawn(async move {
            let mut due = Some(due);
            while let Some(at) = due {
                tokio::time::sleep_until(at).await;
                due = shared.expire(id);
            }
        });
    }

    /// Hands the album over when its time is up; otherwise says when to look again. `None` when it is gone.
    fn expire(&self, id: u64) -> Option<Instant> {
        let mut state = self.lock();
        let at = state.waiting.iter().position(|album| album.id == id)?;
        let due = state.waiting[at].due;
        if due > Instant::now() {
            return Some(due);
        }
        let album = state.waiting.remove(at)?;
        self.hand_over(&mut state, album);
        None
    }

    /// Starts the handler on a task of its own.
    fn hand_over(&self, state: &mut State, album: Waiting) {
        let (kind, ..) = album.key;
        let album = Album { messages: album.parts };
        let about = HandlerError::about(kind, &album.messages[0], Error::Timeout);
        let (handler, client) = (self.handler.clone(), album.client().clone());
        let running = &mut state.running.0;
        while running.try_join_next().is_some() {}
        running.spawn(run_reported_about(client.clone(), about, async move {
            tokio::select! {
                biased;
                result = handler(album) => result,
                () = out_of_time(&client) => Err(Error::Timeout),
            }
        }));
    }

    /// Hands over every album still waiting, then waits for the handlers. `run` waits for this without a limit, so
    /// past the deadline of `stop_with_timeout` an `on_error` that hangs is left running after `REPORT_GRACE`. After
    /// a lost connection nobody asked for a stop and no deadline comes, so what runs then is left after it too.
    async fn finish(&self, client: &Client) {
        let mut running = {
            let mut state = self.lock();
            while let Some(album) = state.waiting.pop_front() {
                self.hand_over(&mut state, album);
            }
            std::mem::take(&mut state.running)
        };
        let handled = async { while running.0.join_next().await.is_some() {} };
        let expired = async {
            let stopping = *client.0.stop.borrow();
            if stopping {
                out_of_time(client).await;
            }
            tokio::time::sleep(REPORT_GRACE).await;
        };
        tokio::select! {
            () = handled => {}
            () = expired => {}
        }
    }
}

/// Returns at the deadline `stop_with_timeout` set, even one set after `stop`; never without one.
async fn out_of_time(client: &Client) {
    let mut stop = client.0.stop.subscribe();
    loop {
        let deadline = *client.0.stop_deadline.lock().unwrap_or_else(PoisonError::into_inner);
        let expired = async {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = expired => return,
            // The deadline was set, moved up or cleared.
            Ok(()) = stop.changed() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Called without `run`, whose wait for the storage's own thread lets a paused clock jump.
    #[tokio::test(start_paused = true)]
    async fn a_report_that_hangs_cannot_hold_stop_up() {
        let (client, _recorder) = Client::recording();
        let handler = callback(|_: Album| std::future::ready(Ok(())));
        let shared = Shared { handler, wait: MAX_WAIT, state: Mutex::default() };
        shared.lock().running.0.spawn(std::future::pending::<()>());
        client.stop_with_timeout(Duration::from_secs(1));
        let finished = tokio::time::timeout(Duration::from_secs(60), shared.finish(&client)).await;
        assert!(finished.is_ok(), "the stop hook hangs");
    }
}
