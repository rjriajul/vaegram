//! Broadcasts: [`Broadcast`] sends one message to many chats, paced under Telegram's limit, and says which chats are
//! gone.
//!
//! ```no_run
//! use vaegram::plugins::{Broadcast, BroadcastHandle};
//! use vaegram::prelude::*;
//!
//! const OWNER: i64 = 42;
//!
//! /// `/broadcast`, sent as a reply to a message, sends that message to everyone.
//! async fn send_to_all(msg: Message, Dep(broadcast): Dep<BroadcastHandle>) -> Result<()> {
//!     let Some(message) = msg.reply_to_message().await? else { return Ok(()) };
//!     let chats = [1, 2, 3]; // every chat in the bot's database
//!     let job = broadcast.copy(&message).to(chats).start()?;
//!     // On a task of its own, so the handler returns and the owner's next command isn't held up.
//!     tokio::spawn(async move {
//!         let report = job.wait().await;
//!         // Now delete the chats in `report.gone` from the database.
//!         let text = format!("Sent to {} chats, {} are gone.", report.sent.len(), report.gone.len());
//!         if let Err(error) = msg.reply(text).await {
//!             eprintln!("couldn't report the broadcast: {error}");
//!         }
//!     });
//!     Ok(())
//! }
//!
//! # fn f(client: &Client) -> Result<()> {
//! client.plugin(Broadcast::new())?;
//! let mut router = Router::new();
//! router.message().handle(filters::command("broadcast") & filters::user(OWNER), send_to_all);
//! client.include_router(router);
//! # Ok(()) }
//! ```
//!
//! Telegram lets a bot send [about 30 messages a second](https://core.telegram.org/bots/faq#broadcasting-to-users) in
//! bulk, and what the bot's handlers send counts too, so a broadcast starts 25 a second unless [`Broadcast::rate`]
//! says otherwise.
//!
//! - A job sends to each chat at most once. The client's own retry policy sleeps off a FLOOD_WAIT, and the whole job
//!   pauses with it: while a send takes longer than a second, no new one starts. When the policy hands a FLOOD_WAIT
//!   over, that chat has failed and the job waits as long as Telegram asked before the next one.
//! - One job runs at a time, and the next one waits for it.
//! - Wait for a job in a spawned task, as above, not in the handler. A handler that waits holds up the user's next
//!   updates under [`ordered`](crate::ClientBuilder::ordered) or the `Sessions` plugin, a `/cancel` among them.
//! - A job ends when the client stops or its login is gone. The chats it didn't get to are in
//!   [`BroadcastReport::left`], ready for a new job. `run` waits for the report, but not for a task you spawned: to
//!   save the report on a stop, keep the task's handle and await it after `run` returns.
//! - Jobs live in memory: a process killed in the middle of one loses its report.
//! - One message is copied, not the whole album it is part of. Over MTProto a kind of message that
//!   [`Message::copy`](crate::types::Message::copy) can't copy, such as a poll, is refused at the start.

use std::collections::HashSet;
use std::fmt;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::task::Poll;
use std::time::Duration;

use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until};

use super::{Plugin, Setup};
use crate::Client;
use crate::client::Inner;
use crate::errors::{Error, Result};
use crate::methods::CopyMessage;
use crate::raw::base::MessageMedia;
use crate::types::{Message, Text};

/// Messages a second unless [`Broadcast::rate`] is set; the rest of Telegram's 30 is for the bot's handlers.
const RATE: u32 = 25;
/// The most messages a second Telegram takes from a bot that doesn't pay for more.
const MAX_RATE: u32 = 30;
/// How many sends may wait for their answer at once.
const IN_FLIGHT: usize = 10;
/// A send that takes longer than this is most likely sleeping off a FLOOD_WAIT, so no new one starts beside it.
const HELD_UP: Duration = Duration::from_secs(1);
/// How long a job that ends early waits for the sends under way.
const GRACE: Duration = Duration::from_secs(5);
/// What a job leaves of the time `stop_with_timeout` gives, for a handler to do something with the report.
const REPORT_TIME: Duration = Duration::from_millis(500);

/// The errors that mean a user can't get messages from this account any more: they blocked it, deleted their account,
/// or never started it. After the MTProto names come those of Bot API answers without one.
const USER_GONE: [&str; 7] = [
    "USER_IS_BLOCKED",
    "INPUT_USER_DEACTIVATED",
    "PEER_ID_INVALID",
    "USER_IS_DEACTIVATED",
    "CHAT_NOT_FOUND",
    "PRIVATE_CHAT_NOT_FOUND",
    "BOT_CAN_T_INITIATE_CONVERSATION_WITH_A_USER",
];
/// The same for a group or channel: it was deleted, or this account was removed from it.
const GROUP_GONE: [&str; 10] = [
    "PEER_ID_INVALID",
    "CHAT_ID_INVALID",
    "CHANNEL_INVALID",
    "CHANNEL_PRIVATE",
    "CHAT_NOT_FOUND",
    "THE_GROUP_CHAT_WAS_DELETED",
    "BOT_WAS_KICKED_FROM_THE_GROUP_CHAT",
    "BOT_IS_NOT_A_MEMBER_OF_THE_GROUP_CHAT",
    "BOT_IS_NOT_A_MEMBER_OF_THE_SUPERGROUP_CHAT",
    "BOT_IS_NOT_A_MEMBER_OF_THE_CHANNEL_CHAT",
];

/// The plugin that sends one message to many chats. Handlers use it through a [`BroadcastHandle`]. The
/// [module docs](self) have an example and the limits.
#[must_use = "add it to a bot with client.plugin(..)"]
#[derive(Debug)]
pub struct Broadcast {
    handle: BroadcastHandle,
    rate: u32,
}

impl Broadcast {
    /// A broadcast plugin that sends 25 messages a second.
    pub fn new() -> Self {
        let core = Core {
            installed: OnceLock::new(),
            turn: tokio::sync::Mutex::new(Instant::now()),
            halt: watch::Sender::new(()),
        };
        Broadcast { handle: BroadcastHandle(Arc::new(core)), rate: RATE }
    }

    /// How many messages go out in a second, 25 unless set. It must be from 1 to 30, the most Telegram takes from a
    /// bot for free; leave room for what the bot's handlers send meanwhile.
    pub fn rate(mut self, messages_per_second: u32) -> Self {
        self.rate = messages_per_second;
        self
    }

    /// The handle handlers get as a [`Dep`](crate::handlers::Dep), for code outside them. It starts jobs once the
    /// plugin is installed.
    pub fn handle(&self) -> BroadcastHandle {
        self.handle.clone()
    }
}

impl Default for Broadcast {
    fn default() -> Self {
        Broadcast::new()
    }
}

impl Plugin for Broadcast {
    fn name(&self) -> &str {
        "broadcast"
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        if !(1..=MAX_RATE).contains(&self.rate) {
            return Err(Error::InvalidArgument("set the rate of Broadcast to 1 to 30 messages a second"));
        }
        let core = self.handle.0.clone();
        // `install` takes the plugin, so this is the only time it's set.
        let _ = core.installed.set((Arc::downgrade(&setup.client().0), Duration::from_secs(1) / self.rate));
        setup.provide(self.handle);
        setup.on_stop(move |_| {
            let core = core.clone();
            async move {
                core.halt.send_replace(());
                // Every job holds a receiver until its report is out.
                core.halt.closed().await;
                Ok(())
            }
        });
        Ok(())
    }
}

/// What the handles of one plugin share.
struct Core {
    /// The client, and the time from one send to the next. Weak, since the client holds a handle.
    installed: OnceLock<(Weak<Inner>, Duration)>,
    /// Held by the job that is running. Inside is when the next send may start.
    turn: tokio::sync::Mutex<Instant>,
    /// Tells the jobs that `run` is returning.
    halt: watch::Sender<()>,
}

/// Starts broadcasts; handlers take it as `Dep<BroadcastHandle>`. Clones are cheap and share the one-job-at-a-time
/// queue.
#[derive(Clone)]
pub struct BroadcastHandle(Arc<Core>);

impl fmt::Debug for BroadcastHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BroadcastHandle").finish_non_exhaustive()
    }
}

impl BroadcastHandle {
    /// Prepares a broadcast that copies `message`, its keyboard included, without a link to the original.
    ///
    /// Over MTProto the message goes out as it is held here, so deleting the original doesn't stop the broadcast. In
    /// Bot API mode Telegram copies the original each time, so keep it until the job is done.
    pub fn copy(&self, message: &Message) -> BroadcastDraft {
        self.draft(Content::Copy(Mutex::new(Arc::new(message.clone()))))
    }

    /// Prepares a broadcast of a text message, read in the client's default parse mode as
    /// [`send_message`](Client::send_message) reads it.
    pub fn text(&self, text: impl Into<Text>) -> BroadcastDraft {
        self.draft(Content::Text(text.into()))
    }

    fn draft(&self, content: Content) -> BroadcastDraft {
        BroadcastDraft { handle: self.clone(), content, chats: Vec::new() }
    }
}

/// What a broadcast sends.
enum Content {
    /// Replaced by the same message fetched again when its file reference expires.
    Copy(Mutex<Arc<Message>>),
    Text(Text),
}

/// A broadcast being prepared, from [`BroadcastHandle::copy`] or [`BroadcastHandle::text`].
#[must_use = "a broadcast sends nothing until .start()"]
pub struct BroadcastDraft {
    handle: BroadcastHandle,
    content: Content,
    chats: Vec<i64>,
}

impl fmt::Debug for BroadcastDraft {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BroadcastDraft").field("chats", &self.chats.len()).finish_non_exhaustive()
    }
}

impl BroadcastDraft {
    /// Adds the chats to send to, by id. An id that comes twice counts once.
    pub fn to(mut self, chat_ids: impl IntoIterator<Item = i64>) -> Self {
        self.chats.extend(chat_ids);
        self
    }

    /// Starts sending on a task of its own, after the jobs started before it. Dropping the returned job doesn't stop
    /// it; [`BroadcastJob::cancel`] does.
    ///
    /// Fails with `Error::InvalidArgument` when the plugin isn't installed, for a service message, and, over MTProto,
    /// for a rich message, which would lose its formatting, and for media that can't be copied, such as a poll.
    ///
    /// # Panics
    ///
    /// Outside a Tokio runtime.
    pub fn start(self) -> Result<BroadcastJob> {
        let BroadcastDraft { handle: BroadcastHandle(core), content, mut chats } = self;
        let Some((client, gap)) = core.installed.get() else {
            return Err(Error::InvalidArgument("add Broadcast with client.plugin(..) before starting a broadcast"));
        };
        let (client, gap) = (Client(client.upgrade().ok_or(Error::Disconnected)?, None), *gap);
        if let Content::Copy(message) = &content {
            check_copy(&client, &lock(message))?;
        }
        let mut seen = HashSet::with_capacity(chats.len());
        chats.retain(|chat| seen.insert(*chat));
        drop(seen);
        let shared = Arc::new(Shared {
            progress: Mutex::new(BroadcastProgress { total: chats.len(), ..Default::default() }),
            cancel: Notify::new(),
            done: watch::Sender::new(None),
        });
        let halt = core.halt.subscribe();
        let job = BroadcastJob(shared.clone());
        tokio::spawn(run(Task { core, client, gap, content: Arc::new(content), chats, shared, halt }));
        Ok(job)
    }
}

/// Refuses the messages every chat would get wrong or not at all.
fn check_copy(client: &Client, message: &Message) -> Result<()> {
    if message.service.is_some() {
        return Err(Error::InvalidArgument("a service message can't be broadcast"));
    }
    // There Telegram makes the copy itself, a rich message's formatting included.
    #[cfg(feature = "bot-api")]
    if client.0.bot_api.is_some() {
        return Ok(());
    }
    #[cfg(not(feature = "bot-api"))]
    let _ = client;
    if message.rich_message.is_some() {
        return Err(Error::InvalidArgument("a rich message can't be broadcast: its copy would be plain text"));
    }
    // The kinds `copy_message` copies.
    match &message.raw.media {
        None
        | Some(
            MessageMedia::MessageMediaEmpty
            | MessageMedia::MessageMediaWebPage(_)
            | MessageMedia::MessageMediaWidget(_)
            | MessageMedia::MessageMediaPhoto(_)
            | MessageMedia::MessageMediaDocument(_)
            | MessageMedia::MessageMediaGeo(_)
            | MessageMedia::MessageMediaVenue(_)
            | MessageMedia::MessageMediaContact(_)
            | MessageMedia::MessageMediaDice(_),
        ) => Ok(()),
        Some(_) => Err(Error::InvalidArgument("this kind of message can't be copied, so it can't be broadcast")),
    }
}

/// How far a broadcast is, from [`BroadcastJob::progress`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct BroadcastProgress {
    /// How many chats the job was given, each counted once.
    pub total: usize,
    /// How many got the message.
    pub sent: usize,
    /// How many are gone, as in [`BroadcastReport::gone`].
    pub gone: usize,
    /// How many were refused for another reason, as in [`BroadcastReport::failed`].
    pub failed: usize,
    /// How many may have got the message or not, as in [`BroadcastReport::unknown`].
    pub unknown: usize,
}

impl BroadcastProgress {
    /// How many chats have no result yet.
    pub fn left(&self) -> usize {
        self.total - self.sent - self.gone - self.failed - self.unknown
    }
}

/// What a broadcast did, from [`BroadcastJob::wait`]. Every chat is in exactly one of the lists.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct BroadcastReport {
    /// The chats that got the message.
    pub sent: Vec<i64>,
    /// The chats that can't be reached any more, to delete from the bot's database: the user blocked the bot, deleted
    /// their account or never started the bot, or the group or channel was deleted or removed the bot.
    pub gone: Vec<i64>,
    /// The chats that didn't get the message for another reason, with the error: the send was refused, so it can be
    /// tried again. `Error::ChatMigrated` (Bot API mode) carries the group's new id.
    pub failed: Vec<(i64, Error)>,
    /// The chats that may have got the message or not, with the error: no answer came, it couldn't be read, Telegram
    /// had an error of its own, or the job ended while the send was under way. Sending to them again can post the
    /// message twice.
    pub unknown: Vec<(i64, Error)>,
    /// The chats the job didn't get to, because it was cancelled, the client stopped or its login is gone. None of
    /// them was sent anything, so a new job can start with them.
    pub left: Vec<i64>,
}

impl BroadcastReport {
    fn add(&mut self, chat_id: i64, sent: Result<()>, is_bot: bool) {
        match sent {
            Ok(()) => self.sent.push(chat_id),
            Err(error) if is_gone(&error, chat_id, is_bot) => self.gone.push(chat_id),
            Err(error) if is_refusal(&error) => self.failed.push((chat_id, error)),
            Err(error) => self.unknown.push((chat_id, error)),
        }
    }
}

/// Whether `error` means the message was certainly not sent. Any other error counts as unknown.
fn is_refusal(error: &Error) -> bool {
    match error {
        // A 500 or a negative code can come after the message went out; a duplicate means an earlier try did.
        Error::Rpc(e) => (300..500).contains(&e.code) && !e.is("RANDOM_ID_DUPLICATE"),
        Error::BadMessage(_)
        | Error::PeerNotFound(_)
        | Error::InvalidArgument(_)
        | Error::InvalidKeyboard { .. }
        | Error::ChatMigrated { .. } => true,
        _ => false,
    }
}

/// Whether `error`, from a send to `chat_id`, means the chat is gone for good. A user's chat and a group are checked
/// against their own errors: an error about another chat, such as the one a message is copied from, must not get
/// every user deleted.
fn is_gone(error: &Error, chat_id: i64, is_bot: bool) -> bool {
    match error {
        // A user named by a button can be the one not found. A user account's new session doesn't find people the
        // account can still write to.
        Error::PeerNotFound(id) => is_bot && *id == chat_id,
        Error::Rpc(e) => {
            let names: &[&str] = if chat_id > 0 { &USER_GONE } else { &GROUP_GONE };
            names.contains(&e.name.as_str())
        }
        _ => false,
    }
}

/// What a job's task shares with its [`BroadcastJob`]s.
struct Shared {
    progress: Mutex<BroadcastProgress>,
    cancel: Notify,
    done: watch::Sender<Option<Arc<BroadcastReport>>>,
}

/// A broadcast that was started. Clones are the same job, so one handler can wait for it while another cancels it.
#[derive(Clone)]
pub struct BroadcastJob(Arc<Shared>);

impl fmt::Debug for BroadcastJob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BroadcastJob").field("progress", &self.progress()).finish_non_exhaustive()
    }
}

impl BroadcastJob {
    /// How far the job is now.
    pub fn progress(&self) -> BroadcastProgress {
        *lock(&self.0.progress)
    }

    /// Ends the job: no new send starts, and those under way get 5 seconds to finish, or less when
    /// [`stop_with_timeout`](Client::stop_with_timeout) leaves less. [`wait`](Self::wait) then returns the report,
    /// with the chats that weren't reached in [`left`](BroadcastReport::left). It does nothing once the job is done.
    pub fn cancel(&self) {
        self.0.cancel.notify_one();
    }

    /// Waits until the job is done, cancelled or stopped with the client, and returns what it did. It can be called
    /// again, and from several tasks. Call it in a spawned task rather than in a handler, as the
    /// [module docs](self) show.
    pub async fn wait(&self) -> Arc<BroadcastReport> {
        let mut done = self.0.done.subscribe();
        loop {
            let report = done.borrow_and_update().clone();
            if let Some(report) = report {
                return report;
            }
            // Never fails: `self` holds the sender.
            let _ = done.changed().await;
        }
    }
}

/// What a job's task owns.
struct Task {
    core: Arc<Core>,
    client: Client,
    gap: Duration,
    content: Arc<Content>,
    chats: Vec<i64>,
    shared: Arc<Shared>,
    halt: watch::Receiver<()>,
}

/// A send waiting for its answer.
struct Flight {
    chat_id: i64,
    since: Instant,
    task: JoinHandle<Result<()>>,
}

async fn run(task: Task) {
    let Task { core, client, gap, content, mut chats, shared, mut halt } = task;
    let is_bot = lock(&client.0.me).is_bot;
    let mut stop = client.0.stop.subscribe();
    // The client's own signal comes before `run` waits for its handlers, one of which may be waiting for this job.
    // `run` clears it as it returns, which can be too soon to see here; the stop hook's `halt` is never missed.
    let over = async {
        tokio::select! {
            () = shared.cancel.notified() => {}
            _ = halt.changed() => {}
            () = async { drop(stop.wait_for(|stopped| *stopped).await) } => {}
        }
    };
    tokio::pin!(over);

    let mut report = BroadcastReport::default();
    let mut next = 0;
    let turn = tokio::select! {
        biased;
        () = &mut over => None,
        turn = core.turn.lock() => Some(turn),
    };
    if let Some(mut slot) = turn {
        // Oldest first.
        let mut flying: Vec<Flight> = Vec::with_capacity(IN_FLIGHT);
        while next < chats.len() || !flying.is_empty() {
            let held_up = flying.first().is_some_and(|flight| flight.since.elapsed() >= HELD_UP);
            let free = next < chats.len() && flying.len() < IN_FLIGHT && !held_up;
            tokio::select! {
                biased;
                () = &mut over => break,
                (chat_id, sent) = landed(&mut flying) => {
                    if !record(&mut report, &shared, &mut slot, chat_id, sent, is_bot) {
                        break;
                    }
                }
                () = sleep_until(*slot), if free => {
                    let (chat_id, since) = (chats[next], Instant::now());
                    let task = tokio::spawn(send(client.clone(), content.clone(), chat_id));
                    flying.push(Flight { chat_id, since, task });
                    next += 1;
                    *slot = since + gap;
                }
            }
        }
        let ended = Instant::now();
        let mut stop = client.0.stop.subscribe();
        while !flying.is_empty() {
            tokio::select! {
                biased;
                (chat_id, sent) = landed(&mut flying) => {
                    record(&mut report, &shared, &mut slot, chat_id, sent, is_bot);
                }
                () = sleep_until(grace_end(&client, ended)) => break,
                // `stop_with_timeout` called meanwhile may leave less time.
                Ok(()) = stop.changed() => {}
            }
        }
        for flight in flying {
            flight.task.abort();
            record(&mut report, &shared, &mut slot, flight.chat_id, Err(Error::Timeout), is_bot);
        }
    }
    report.left = chats.split_off(next);
    shared.done.send_replace(Some(Arc::new(report)));
}

/// When a job that ended at `ended` gives up on the sends under way: early enough that a handler waiting for the
/// report gets it before `stop_with_timeout` cancels the handler.
fn grace_end(client: &Client, ended: Instant) -> Instant {
    let grace = ended + GRACE;
    match *lock(&client.0.stop_deadline) {
        Some(deadline) => grace.min(deadline.checked_sub(REPORT_TIME).unwrap_or(ended)),
        None => grace,
    }
}

/// Waits for one of `flying` to finish and takes it out; never returns while there is none.
async fn landed(flying: &mut Vec<Flight>) -> (i64, Result<()>) {
    std::future::poll_fn(|cx| {
        for i in 0..flying.len() {
            if let Poll::Ready(sent) = Pin::new(&mut flying[i].task).poll(cx) {
                // A plugin's send hook can panic.
                let sent = sent.unwrap_or_else(|panicked| Err(Error::other(panicked)));
                return Poll::Ready((flying.remove(i).chat_id, sent));
            }
        }
        Poll::Pending
    })
    .await
}

/// Puts a finished send in the report, and moves the next one's `slot` past a FLOOD_WAIT the retry policy handed
/// over. `false` when the client can't send anything more.
fn record(
    report: &mut BroadcastReport,
    shared: &Shared,
    slot: &mut Instant,
    chat_id: i64,
    sent: Result<()>,
    is_bot: bool,
) -> bool {
    let mut usable = true;
    if let Err(error) = &sent {
        // Slow mode is one chat's own.
        if let Some(wait) = error.flood_wait().filter(|_| !error.is("SLOWMODE_WAIT")) {
            *slot = (*slot).max(Instant::now() + wait);
        }
        usable = !matches!(error, Error::Disconnected) && !error.is_unauthorized();
    }
    report.add(chat_id, sent, is_bot);
    let mut progress = lock(&shared.progress);
    (progress.sent, progress.gone) = (report.sent.len(), report.gone.len());
    (progress.failed, progress.unknown) = (report.failed.len(), report.unknown.len());
    usable
}

async fn send(client: Client, content: Arc<Content>, chat_id: i64) -> Result<()> {
    let source = match &*content {
        Content::Text(text) => return client.send_message(chat_id, text.clone()).await.map(drop),
        Content::Copy(source) => source,
    };
    let message = lock(source).clone();
    match copy(&client, &message, chat_id).await {
        // A long job outlives the message's file reference. Telegram refused the send, so it can go again.
        Err(error) if error.is_file_reference_error() => {
            let Some(fresh) = fetch_again(&client, &message).await else { return Err(error) };
            let fresh = Arc::new(fresh);
            *lock(source) = fresh.clone();
            copy(&client, &fresh, chat_id).await.map(drop)
        }
        sent => sent.map(drop),
    }
}

/// A copy of `message` as it is held, so a job makes one request for each chat and an error is never about the
/// chat the message came from.
fn copy<'a>(client: &'a Client, message: &Message, chat_id: i64) -> CopyMessage<'a> {
    let copy = client.copy_message(chat_id, message.chat.id, message.id).held(message.raw.clone());
    match message.reply_markup() {
        Some(markup) => copy.reply_markup(markup),
        None => copy,
    }
}

async fn fetch_again(client: &Client, message: &Message) -> Option<Message> {
    client.get_messages_without_extras(message.chat.id, &[message.id]).await.ok()?.pop()?
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
