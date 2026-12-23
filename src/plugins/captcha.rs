//! Keeps simple bots out of groups: a new member can't write until they press the emoji a message asks them for.
//!
//! ```no_run
//! use std::time::Duration;
//!
//! use vaegram::plugins::Captcha;
//! use vaegram::prelude::*;
//!
//! # fn f(client: &Client) -> Result<()> {
//! client.plugin(Captcha::new().timeout(Duration::from_secs(60)))?;
//! # Ok(()) }
//! ```
//!
//! A new member is muted, and one message names them, with six emoji buttons. The right button gives them the group's
//! own permissions again and deletes the message. After a second wrong one, or when the time is up (2 minutes unless
//! set), they are removed from the group and the message is deleted. The buttons work only for the member named.
//!
//! Limits:
//!
//! - It works in every supergroup where the bot is an administrator with the right to ban users. Without that right
//!   nobody is muted or asked, and the error reaches [`Client::on_error`](crate::Client::on_error), at most once an
//!   hour for each group. The bot's own handlers get every join and leave, whether the captcha worked or not.
//!   Telegram can't mute a single member of a basic group, so there nothing happens.
//! - Bots, members an administrator added, and members whose join request was approved are not asked. Neither is
//!   someone who was muted before they came back: they stay muted.
//! - A join the bot hears of more than 5 minutes late, as after a long downtime, is not asked about either.
//! - In Bot API mode that is judged by this machine's clock: if it runs over 5 minutes fast, nobody is asked.
//! - If the process is killed right after a member answered, they can be asked once more when it is back.
//! - "Removed" is a ban lifted at once, so they can join again right away and get a new question. A ban for a short
//!   while would need this machine's clock to be right: Telegram reads an end that is too near as "forever".
//! - An administrator who removes a waiting member, or changes their rights, has the last word: the message is
//!   deleted and nothing else is changed.
//! - At most 50 members of one group wait at a time. While 50 do, as in a raid, whoever joins next is removed
//!   without a question and can join again later. So is one whom Telegram's flood limits keep the bot from asking
//!   within the time to answer. Past 10,000 members dealt with at a time, over all groups, new ones aren't asked.
//! - Who is waiting lives in memory. After a restart those members are still muted, the old message is still there
//!   and nobody is removed when the time is up. A member who presses a button of their old message gets a new
//!   question; an administrator can also lift the restriction by hand, or remove them. In Bot API mode only that
//!   helps, since Telegram doesn't say there whose restriction it is. Stopping [`run`](crate::Client::run) has the
//!   same effect as a restart; it waits up to 5 seconds for removals and the like that are under way.
//! - It stops bots that join and post, not one written to read the question.

use std::collections::{HashMap, HashSet, VecDeque};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout_at};

use crate::Client;
use crate::crypto::random;
use crate::dispatcher::router::run_reported_about;
use crate::enums::{ChatJoinType, ChatMemberStatus, MemberQuery};
use crate::errors::{Error, Result};
use crate::filters;
use crate::handlers::{HandlerError, Router, UpdateKind};
use crate::plugins::{Plugin, Setup};
use crate::types::{
    CallbackQuery, ChatMember, ChatMemberUpdated, ChatPermissions, InlineAction, InlineKeyboardButton,
    InlineKeyboardMarkup, Message, ReplyMarkup, ServiceAction, Text, User,
};

/// What the callback data of the buttons starts with; the member's id, the question's token and the button's place
/// follow.
pub(super) const PREFIX: &str = "vg:captcha:";
/// How many buttons a question has, and how many of them go in a row.
const BUTTONS: usize = 6;
const PER_ROW: usize = 3;
/// The most members of one group waiting at a time.
const MAX_PENDING: usize = 50;
/// The most joins remembered as dealt with, over all groups; the oldest goes first.
const MAX_HANDLED: usize = 1024;
/// The shortest time to answer that can be set.
const MIN_TIMEOUT: Duration = Duration::from_secs(10);
/// Telegram's limit for the text that answers a press.
const MAX_ALERT: usize = 200;
/// The errors that every join in a group meets until its owner changes something.
const STANDING: [&str; 5] =
    ["CHAT_ADMIN_REQUIRED", "RIGHT_FORBIDDEN", "CHANNEL_PRIVATE", "CHAT_WRITE_FORBIDDEN", "CHAT_SEND_PLAIN_FORBIDDEN"];
/// How often one of those is reported for a group.
const REPORT_EVERY: Duration = Duration::from_secs(60 * 60);
/// The most of those reports remembered; a full list is emptied.
const MAX_REPORTED: usize = 1024;
/// How long to wait before each new try at taking a mute off, or at removing a member.
const AGAIN: [Duration; 2] = [Duration::from_secs(5), Duration::from_secs(20)];
/// The longest flood wait such a try waits out.
const MAX_FLOOD: Duration = Duration::from_secs(10 * 60);
/// The most members with a task at a time, over all groups. More at once go unasked.
const MAX_TASKS: usize = 10_000;
/// How old a join may be, in seconds, for the member to be asked.
const MAX_AGE: i64 = 5 * 60;
/// How long stopping waits for what is under way.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// The plugin that asks new members to prove they're human. The [module docs](self) have an example and the limits.
#[derive(Debug)]
#[must_use = "a plugin does nothing until it is added with `Client::plugin`"]
pub struct Captcha {
    timeout: Duration,
    emojis: Vec<(String, String)>,
    question: String,
    wrong: String,
    failed: String,
    not_yours: String,
    outdated: String,
}

impl Captcha {
    /// A captcha with 2 minutes to answer and English texts.
    pub fn new() -> Self {
        let emojis = [
            ("🐱", "cat"),
            ("🐶", "dog"),
            ("🦁", "lion"),
            ("🐸", "frog"),
            ("🐘", "elephant"),
            ("🐢", "turtle"),
            ("🐟", "fish"),
            ("🦋", "butterfly"),
            ("🍎", "apple"),
            ("🍌", "banana"),
            ("🍕", "pizza"),
            ("🚗", "car"),
            ("🚀", "rocket"),
            ("🌵", "cactus"),
            ("🔑", "key"),
            ("🎈", "balloon"),
        ];
        Captcha {
            timeout: Duration::from_secs(120),
            emojis: Vec::new(),
            question: "{user}, press the {answer} to show you're not a bot. You have {seconds} seconds.".into(),
            wrong: "That's not it. You have one more try.".into(),
            failed: "Wrong again. Join the group again for a new try.".into(),
            not_yours: "These buttons are for someone else.".into(),
            outdated: "This question is out of date. If you can't write here, ask an admin.".into(),
        }
        .emojis(emojis)
    }

    /// How long a member has to answer, at least 10 seconds; 2 minutes unless set.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The emoji on the buttons, each with the name the question calls it by, in place of the English ones. At least
    /// 6, all different; each question picks 6 at random.
    pub fn emojis<E: Into<String>, N: Into<String>>(mut self, emojis: impl IntoIterator<Item = (E, N)>) -> Self {
        self.emojis = emojis.into_iter().map(|(emoji, name)| (emoji.into(), name.into())).collect();
        self
    }

    /// The message to a new member, sent as plain text. `{user}` is their name, as a mention, and `{answer}` the name
    /// of the emoji to press: it needs both. `{seconds}` is the time they have.
    pub fn question(mut self, text: impl Into<String>) -> Self {
        self.question = text.into();
        self
    }

    /// The alert for the first wrong press, at most 200 characters.
    pub fn wrong(mut self, text: impl Into<String>) -> Self {
        self.wrong = text.into();
        self
    }

    /// The alert for the second wrong press, which removes the member, at most 200 characters.
    pub fn failed(mut self, text: impl Into<String>) -> Self {
        self.failed = text.into();
        self
    }

    /// The alert for anyone else pressing the buttons, at most 200 characters.
    pub fn not_yours(mut self, text: impl Into<String>) -> Self {
        self.not_yours = text.into();
        self
    }

    /// The alert for a press on a question that no longer counts, at most 200 characters.
    pub fn outdated(mut self, text: impl Into<String>) -> Self {
        self.outdated = text.into();
        self
    }

    fn check(&self) -> Result<()> {
        if self.timeout < MIN_TIMEOUT {
            return Err(Error::InvalidArgument("give Captcha a timeout of at least 10 seconds"));
        }
        let emojis: HashSet<&str> = self.emojis.iter().map(|(emoji, _)| emoji.trim()).collect();
        let names: HashSet<&str> = self.emojis.iter().map(|(_, name)| name.trim()).collect();
        let all = self.emojis.len();
        if all < BUTTONS || emojis.len() < all || names.len() < all || emojis.contains("") || names.contains("") {
            return Err(Error::InvalidArgument(
                "give Captcha at least 6 emojis, all different, each with its own name",
            ));
        }
        if !self.question.contains("{user}") || !self.question.contains("{answer}") {
            return Err(Error::InvalidArgument("put {user} and {answer} in Captcha's question"));
        }
        let alerts = [&self.wrong, &self.failed, &self.not_yours, &self.outdated];
        if alerts.iter().any(|text| text.is_empty() || text.chars().count() > MAX_ALERT) {
            return Err(Error::InvalidArgument("give each of Captcha's alerts 1 to 200 characters"));
        }
        Ok(())
    }

    /// The question's text. Built in one pass, so a name with `{answer}` in it stays as it is.
    fn ask(&self, user: &User, answer: &str) -> Text {
        let mut text = Text::new();
        let mut rest = self.question.as_str();
        while let Some(at) = rest.find('{') {
            text = text.plain(&rest[..at]);
            rest = &rest[at..];
            text = if let Some(after) = rest.strip_prefix("{user}") {
                rest = after;
                let name = user.full_name();
                // A deleted account has no name, and a mention needs a text.
                text.mention(if name.trim().is_empty() { user.id.to_string() } else { name }, user.id)
            } else if let Some(after) = rest.strip_prefix("{answer}") {
                rest = after;
                text.plain(answer)
            } else if let Some(after) = rest.strip_prefix("{seconds}") {
                rest = after;
                text.plain(self.timeout.as_secs().to_string())
            } else {
                rest = &rest[1..];
                text.plain("{")
            };
        }
        text.plain(rest)
    }
}

impl Default for Captcha {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for Captcha {
    fn name(&self) -> &str {
        "captcha"
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        self.check()?;
        let gate = Arc::new(Gate { settings: self, state: Mutex::default(), reported: Mutex::default() });

        // Not stopped, never an `Err`, and done at once: the bot's own handlers, such as a welcome, get these too.
        let mut members = Router::new();
        let on = gate.clone();
        let comings = filters::new_chat_members() | filters::left_chat_member();
        members.on_message(filters::supergroup() & comings, move |msg| {
            on.service_message(&msg);
            std::future::ready(Ok(()))
        });
        let on = gate.clone();
        members.on_chat_member_updated(filters::supergroup(), move |update| {
            on.member_updated(&update);
            std::future::ready(Ok(()))
        });
        setup.include_router(members);

        let mut buttons = Router::new();
        let on = gate.clone();
        buttons.on_callback_query(filters::data_prefix(PREFIX), move |query| on.clone().pressed(query));
        setup.include_router(buttons).stop();

        setup.on_stop(move |client| {
            let gate = gate.clone();
            async move {
                gate.finish(&client).await;
                Ok(())
            }
        });
        Ok(())
    }
}

/// What the task of a member is told. A later one here outranks those before it: only one waits to be read.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Event {
    /// The bot itself gave them their rights back: by an earlier lift, or by a command of its own. Telegram knows
    /// how they are now.
    Look,
    /// Somebody else removed them, or changed their rights.
    Decided,
    /// They pressed a second wrong button.
    Failed,
    /// They pressed the right button.
    Right,
    /// They left. Telegram keeps the mute on them, so it has to be lifted.
    Left,
    /// They joined again: they need a new question.
    Back,
    /// They were banned until this time, 0 for good. The bot's mute may have taken the ban's place since.
    Banned(i32),
}

/// A member with a task of their own, [`Gate::own`]. It alone changes their rights and sends and deletes their
/// question, one request after the other; handlers only leave it an event here.
struct Member {
    /// When they joined last, as Telegram dates it.
    date: i32,
    /// Whether they left since.
    away: bool,
    /// Who added them, when they didn't join by themselves.
    by: Option<User>,
    /// Whether they count as one who waits.
    asking: bool,
    /// The token of the question a press can answer now, and the place of its right button.
    question: Option<(u32, usize)>,
    /// Whether they pressed a wrong button already.
    tried: bool,
    event: Option<Event>,
    /// Wakes the task for an event, or to stop.
    wake: Arc<Notify>,
}

/// What the task of a member works with.
struct Visit {
    client: Client,
    chat_id: i64,
    user: User,
    wake: Arc<Notify>,
}

/// A step of a task. Boxed for its size: a future that holds others by value soon outgrows a thread's stack.
type Step<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

#[derive(Default)]
struct State {
    /// The members with a task, by chat and user. A chat without any has no entry.
    chats: HashMap<i64, HashMap<i64, Member>>,
    /// Joins dealt with, by chat, user and date: a join comes in two updates, and the second can be late.
    handled: VecDeque<(i64, i64, i32)>,
    running: JoinSet<()>,
    stopping: bool,
}

impl State {
    fn get(&mut self, chat_id: i64, user_id: i64) -> Option<&mut Member> {
        self.chats.get_mut(&chat_id)?.get_mut(&user_id)
    }

    fn tell(&mut self, chat_id: i64, user_id: i64, event: Event) {
        if let Some(member) = self.get(chat_id, user_id) {
            member.event = member.event.max(Some(event));
            member.wake.notify_one();
        }
    }

    /// Somebody changed the member's place in the group at `date`; `left` when they are out of it now.
    fn changed(&mut self, chat_id: i64, user_id: i64, date: i32, event: Event, left: bool) {
        if left {
            self.handled.retain(|&(chat, user, joined)| (chat, user) != (chat_id, user_id) || joined > date);
        }
        // One of the same second can be from before they joined, so it is left out here. Should it be newer after
        // all, `place` shows what it did before anything is done to the member.
        if let Some(member) = self.get(chat_id, user_id).filter(|member| date > member.date) {
            member.away |= left;
            self.tell(chat_id, user_id, event);
        }
    }

    /// Whether the join of `date` needs no new task.
    fn seen(&mut self, chat_id: i64, user_id: i64, date: i32, by: &Option<User>) -> bool {
        // The two updates about one join can be dated a second apart.
        if let Some(member) = self.get(chat_id, user_id) {
            if date > member.date {
                let again = member.away || date > member.date.saturating_add(1);
                (member.date, member.away) = (date, false);
                if again {
                    // Even over a ban: it is lifted, or they couldn't be back.
                    (member.by, member.event) = (by.clone(), Some(Event::Back));
                    member.wake.notify_one();
                }
            }
            return true;
        }
        let same = |&(chat, user, last): &(i64, i64, i32)| {
            (chat, user) == (chat_id, user_id) && date <= last.saturating_add(1)
        };
        self.handled.iter().any(same)
    }

    /// Counts the member among those who wait, unless `MAX_PENDING` of the group do.
    fn claim(&mut self, chat_id: i64, user_id: i64) -> bool {
        let Some(members) = self.chats.get_mut(&chat_id) else { return false };
        let full = members.values().filter(|member| member.asking).count() >= MAX_PENDING;
        match members.get_mut(&user_id) {
            Some(member) if !full => member.asking = true,
            _ => return false,
        }
        true
    }

    /// Ends the member's task, unless they are back: then it goes on with them. Returns the event left over.
    /// `remember` keeps the join from being handled again.
    fn close(&mut self, chat_id: i64, user_id: i64, remember: bool) -> Option<Event> {
        let members = self.chats.get_mut(&chat_id)?;
        let member = members.get_mut(&user_id)?;
        if member.event == Some(Event::Back) {
            (member.asking, member.question) = (false, None);
            return member.event.take();
        }
        let member = members.remove(&user_id)?;
        if members.is_empty() {
            self.chats.remove(&chat_id);
        }
        // The next join of one who left is a new one, however soon it comes.
        if remember && !member.away && member.date > 0 {
            if self.handled.len() >= MAX_HANDLED {
                self.handled.pop_front();
            }
            self.handled.push_back((chat_id, user_id, member.date));
        }
        // One who was never asked has no mute from here to lift.
        member.event.filter(|&event| member.asking || event != Event::Left)
    }
}

/// What ends a member's wait.
enum Woken {
    Event(Event),
    TimeUp,
    Stopped,
}

/// What a press comes to.
enum Verdict {
    Right,
    Wrong,
    Failed,
    Outdated,
    /// They have no task: the question may be from before a restart.
    Unknown,
}

/// Where Telegram has a member now. In Bot API mode it doesn't say whose mute or ban it is, so there any counts as
/// the bot's.
#[derive(Clone, Copy)]
enum Place {
    /// In the group, with nothing taken from them.
    Free,
    /// In the group, under the bot's mute.
    Held,
    /// Out of the group, with the bot's mute still on them.
    Away,
    /// Banned by the bot.
    Banned,
    /// Nothing to change: gone without a trace, or muted, banned or promoted by an administrator.
    Settled,
}

/// The installed plugin: its settings and who is waiting.
struct Gate {
    settings: Captcha,
    state: Mutex<State>,
    /// When each of the `STANDING` errors was last reported, by chat.
    reported: Mutex<HashMap<(i64, &'static str), Instant>>,
}

impl Gate {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `error` was reported for this chat not long ago. When not, it counts as reported now.
    fn told(&self, chat_id: i64, error: &Error) -> bool {
        let Some(name) = STANDING.into_iter().find(|name| error.is(name)) else { return false };
        let mut reported = self.reported.lock().unwrap_or_else(PoisonError::into_inner);
        let (key, now) = ((chat_id, name), Instant::now());
        if reported.get(&key).is_some_and(|&last| now.duration_since(last) < REPORT_EVERY) {
            return true;
        }
        if reported.len() >= MAX_REPORTED {
            reported.clear();
        }
        reported.insert(key, now);
        false
    }

    /// Someone joined or left, as the chat's service message tells.
    fn service_message(self: &Arc<Self>, msg: &Message) {
        match &msg.service {
            Some(ServiceAction::NewChatMembers(users)) if msg.chat_join_type != Some(ChatJoinType::ByRequest) => {
                // Without a user behind it, an anonymous administrator added them.
                let Some(by) = &msg.from_user else { return };
                for user in users {
                    self.joined(msg.client(), msg.chat.id, user, by, msg.date);
                }
            }
            Some(ServiceAction::LeftChatMember(user)) => {
                let alone = msg.from_user.as_ref().is_some_and(|by| by.id == user.id);
                let event = if alone { Event::Left } else { Event::Decided };
                self.lock().changed(msg.chat.id, user.id, msg.date, event, true);
            }
            _ => {}
        }
    }

    /// A member's place in the chat changed.
    fn member_updated(self: &Arc<Self>, update: &ChatMemberUpdated) {
        let (client, chat_id, by) = (update.client(), update.chat.id, &update.from_user);
        let was_in = update.old_chat_member.as_ref().is_some_and(|old| old.is_member);
        let me = own_id(client);
        match (&update.old_chat_member, &update.new_chat_member) {
            (Some(old), Some(new))
                if by.id == me
                    && old.status == ChatMemberStatus::Banned
                    && new.status == ChatMemberStatus::Restricted =>
            {
                self.lock().tell(chat_id, new.user.id, Event::Banned(old.until_date.unwrap_or(0)));
            }
            (_, Some(new)) if new.is_member && !was_in => {
                let approved = update.via_join_request
                    || update.invite_link.as_ref().is_some_and(|link| link.creates_join_request);
                if !approved {
                    self.joined(client, chat_id, &new.user, by, update.date);
                }
            }
            (_, Some(new)) if new.is_member => {
                let muted = new.status == ChatMemberStatus::Restricted
                    && (by.id == me || new.restricted_by.as_ref().is_some_and(|by| by.id == me));
                if !muted && by.id != new.user.id {
                    let freed = by.id == me && new.status == ChatMemberStatus::Member;
                    let event = if freed { Event::Look } else { Event::Decided };
                    self.lock().changed(chat_id, new.user.id, update.date, event, false);
                }
            }
            // The ban is lifted, so it must not be put back. A mute that landed on it has to go.
            (Some(old), _) if old.status == ChatMemberStatus::Banned => {
                if let Some(member) = self.lock().get(chat_id, old.user.id) {
                    if matches!(member.event, Some(Event::Banned(_))) {
                        member.event = Some(Event::Left);
                    }
                }
            }
            (Some(old), new) if was_in => {
                let event = match new {
                    _ if by.id == old.user.id => Event::Left,
                    Some(new) if by.id != me && new.status == ChatMemberStatus::Banned => {
                        Event::Banned(new.until_date.unwrap_or(0))
                    }
                    _ => Event::Decided,
                };
                self.lock().changed(chat_id, old.user.id, update.date, event, true);
            }
            _ => {}
        }
    }

    /// Starts a task for someone who joined, unless they have one or this join is dealt with.
    fn joined(self: &Arc<Self>, client: &Client, chat_id: i64, user: &User, by: &User, date: i32) {
        if user.is_bot || i64::from(date) < now(client) - MAX_AGE {
            return;
        }
        let by = (by.id != user.id).then(|| by.clone());
        let mut state = self.lock();
        if !state.seen(chat_id, user.id, date, &by) {
            let visit = Visit { client: client.clone(), chat_id, user: user.clone(), wake: Arc::default() };
            self.start(&mut state, visit, date, by, None);
        }
    }

    /// Starts the task of a member who has none; `false` when there are too many. `old` is the press on a question
    /// from before a restart that brought them here.
    fn start(
        self: &Arc<Self>,
        state: &mut State,
        visit: Visit,
        date: i32,
        by: Option<User>,
        old: Option<CallbackQuery>,
    ) -> bool {
        while state.running.try_join_next().is_some() {}
        if state.running.len() >= MAX_TASKS {
            return false;
        }
        let wake = visit.wake.clone();
        let member = Member { date, away: false, by, asking: false, question: None, tried: false, event: None, wake };
        state.chats.entry(visit.chat_id).or_default().insert(visit.user.id, member);
        state.running.spawn(self.clone().own(visit, old));
        true
    }

    /// The task of a member, from their join until they are settled, and on while they come back meanwhile.
    async fn own(self: Arc<Self>, visit: Visit, mut old: Option<CallbackQuery>) {
        let mut known = old.is_some();
        loop {
            let mut lasting = true;
            let work = async {
                let result = Box::pin(self.stay(&visit, old.take(), known)).await;
                lasting = !matches!(&result, Err(error) if !refused(error));
                result
            };
            self.reported(&visit, work).await;
            let event = self.lock().close(visit.chat_id, visit.user.id, lasting);
            match event {
                // The mute they may be under is the bot's own.
                Some(Event::Back) => known = true,
                Some(Event::Banned(until)) => return self.reported(&visit, self.ban(&visit, until)).await,
                Some(Event::Left) => return self.reported(&visit, self.lift(&visit)).await,
                _ => return,
            }
        }
    }

    /// Awaits `work` about the member and reports its error, a standing one once in a while only.
    async fn reported(&self, visit: &Visit, work: impl Future<Output = Result<()>>) {
        let work = async {
            let result = work.await;
            match &result {
                Err(error) if self.told(visit.chat_id, error) => Ok(()),
                _ => result,
            }
        };
        let about = HandlerError::bare(UpdateKind::ChatMemberUpdated, Error::Timeout);
        let about = HandlerError { chat_id: Some(visit.chat_id), user_id: Some(visit.user.id), ..about };
        run_reported_about(visit.client.clone(), about, work).await;
    }

    /// One stay in the group: asks the member and settles what comes of it. `known` tells that a mute of the bot's
    /// own is from the captcha.
    async fn stay(&self, visit: &Visit, old: Option<CallbackQuery>, known: bool) -> Result<()> {
        let (client, chat_id, user_id) = (&visit.client, visit.chat_id, visit.user.id);
        if let Some(query) = &old {
            let open = Box::pin(is_open(query, chat_id)).await;
            if !matches!(open, Ok(true)) || !self.lock().claim(chat_id, user_id) {
                let answered = query.answer().text(&self.settings.outdated).alert().await;
                return open.and(answered);
            }
            self.reported(visit, query.answer().into_future()).await;
        }
        let by = self.lock().get(chat_id, user_id).and_then(|member| member.by.take());
        if let Some(by) = by {
            if is_admin(client, chat_id, &by).await? {
                return if known { self.lift(visit).await } else { Ok(()) };
            }
        }
        // What an update says can be old: whoever left, or was muted or banned since, stays as they are.
        match place(visit).await {
            Ok(Place::Free) => {}
            Ok(Place::Held) | Err(_) if known => {}
            Ok(Place::Away) if known => return self.lift(visit).await,
            Ok(_) => return Ok(()),
            Err(error) => return Err(error),
        }
        if old.is_none() && !self.lock().claim(chat_id, user_id) {
            return self.kick(visit, true).await;
        }

        let ends = Instant::now() + self.settings.timeout;
        let mut muted = false;
        let message_id = loop {
            // The client can sleep off flood waits inside the request, for minutes.
            let wait = match timeout_at(ends, Box::pin(self.ask(visit, &mut muted))).await {
                Ok(Ok(message_id)) => break message_id,
                Ok(Err(error)) => match error.flood_wait() {
                    Some(wait) => wait,
                    None => {
                        // A mute nobody can get out of is worse than a member let in. One that failed may have
                        // worked, unless Telegram refused it.
                        if muted || !refused(&error) {
                            self.lift(visit).await?;
                        }
                        return Err(error);
                    }
                },
                Err(_) => Duration::ZERO,
            };
            if Instant::now() + wait >= ends || self.lock().stopping {
                let kicked = self.kick(visit, !muted).await;
                // A mute that was cut off may have worked too: `lift` sees whether there is one.
                if kicked.is_err() {
                    self.lift(visit).await?;
                }
                return kicked;
            }
            if !self.pause(visit, wait).await {
                return Ok(());
            }
            match place(visit).await {
                Ok(Place::Away) => return self.lift(visit).await,
                Ok(Place::Free) if muted => return Ok(()),
                Ok(Place::Banned | Place::Settled) => return Ok(()),
                _ => {}
            }
        };
        if let Some(message_id) = old.and_then(|query| query.message_id()) {
            self.reported(visit, client.delete_messages(chat_id, &[message_id]).into_future()).await;
        }

        let ends = Instant::now() + self.settings.timeout;
        // Should a step fail for good, the question stays: pressing it again gets the member a new one.
        loop {
            match self.wait(visit, ends).await {
                // The mute and the question stay, as after a restart.
                Woken::Stopped => return Ok(()),
                // Unless they are free by now, the question goes on.
                Woken::Event(Event::Look) => match place(visit).await {
                    Ok(Place::Held) | Err(_) => continue,
                    Ok(Place::Away) => self.lift(visit).await?,
                    Ok(_) => {}
                },
                // What they did may have gone under in the bot's mute, which then has to end some way.
                Woken::Event(Event::Decided) => match look_up(client, chat_id, user_id).await {
                    Ok(member) if !is_ours(client, &member) => {}
                    Ok(member) if !member.is_member => self.lift(visit).await?,
                    _ => continue,
                },
                Woken::Event(Event::Right | Event::Left) => self.lift(visit).await?,
                Woken::Event(Event::Failed) | Woken::TimeUp => self.kick(visit, false).await?,
                Woken::Event(Event::Back | Event::Banned(_)) => {}
            }
            return client.delete_messages(chat_id, &[message_id]).await;
        }
    }

    /// Mutes the member, unless that is done, and sends them a question. Returns its message id.
    async fn ask(&self, visit: &Visit, muted: &mut bool) -> Result<i32> {
        let (client, chat_id, user) = (&visit.client, visit.chat_id, &visit.user);
        if !*muted {
            client.restrict_chat_member(chat_id, user.id, ChatPermissions::new()).await?;
            *muted = true;
        }
        let token = u32::from_le_bytes(random());
        let (picked, answer) = draw(self.settings.emojis.len());
        let button = |(place, &index): (usize, &usize)| {
            let (emoji, _) = &self.settings.emojis[index];
            InlineKeyboardButton::callback(emoji, format!("{PREFIX}{}:{token:08x}:{place}", user.id))
        };
        let buttons: Vec<_> = picked.iter().enumerate().map(button).collect();
        let keyboard = InlineKeyboardMarkup::new(buttons.chunks(PER_ROW).map(<[_]>::to_vec));
        let text = self.settings.ask(user, &self.settings.emojis[picked[answer]].1);
        // Set before the message goes out: a press can come before the answer to the send.
        if let Some(member) = self.lock().get(chat_id, user.id) {
            (member.question, member.tried) = (Some((token, answer)), false);
        }
        Ok(client.send_message(chat_id, text).reply_markup(keyboard).await?.id)
    }

    /// Waits for an event, at most until `until`; when that passes, the question can't be answered any more.
    async fn wait(&self, visit: &Visit, until: Instant) -> Woken {
        let mut late = false;
        loop {
            {
                let mut state = self.lock();
                let stopping = state.stopping;
                let Some(member) = state.get(visit.chat_id, visit.user.id) else { return Woken::Stopped };
                if let Some(event) = member.event {
                    // The last two are for `own`, once the question is gone.
                    member.event = Some(event).filter(|&event| event >= Event::Back);
                    if event > Event::Decided {
                        member.question = None;
                    }
                    return Woken::Event(event);
                }
                if stopping {
                    return Woken::Stopped;
                }
                if late {
                    member.question = None;
                    return Woken::TimeUp;
                }
            }
            late = timeout_at(until, visit.wake.notified()).await.is_err();
        }
    }

    /// Waits before another try, not at all when stopping; `false` when the member's next stay, or the ban to put
    /// back, makes it pointless.
    async fn pause(&self, visit: &Visit, wait: Duration) -> bool {
        let until = Instant::now() + wait;
        loop {
            {
                let mut state = self.lock();
                let stopping = state.stopping;
                let event = state.get(visit.chat_id, visit.user.id).and_then(|member| member.event);
                if event >= Some(Event::Back) {
                    return false;
                }
                if stopping {
                    return true;
                }
            }
            if timeout_at(until, visit.wake.notified()).await.is_err() {
                return true;
            }
        }
    }

    /// Runs `step` with the member's place, and again later when it failed for a reason that may pass. It is told
    /// whether this is such a new try. Nothing here acts on a member without a look at where they are.
    async fn again<'a>(&self, visit: &'a Visit, step: impl Fn(Place, bool) -> Option<Step<'a>>) -> Result<()> {
        let mut waits = AGAIN.into_iter();
        let mut before = false;
        loop {
            let result = match place(visit).await {
                Ok(place) => match step(place, before) {
                    Some(step) => step.await,
                    None => Ok(()),
                },
                Err(error) => Err(error),
            };
            let Err(error) = result else { return Ok(()) };
            let Some(wait) = waits.next().filter(|_| !refused(&error)) else { return Err(error) };
            let wait = wait.max(error.flood_wait().unwrap_or_default());
            if wait > MAX_FLOOD {
                return Err(error);
            }
            // What comes next for them takes the place of this step.
            if !self.pause(visit, wait).await {
                return Ok(());
            }
            before = true;
        }
    }

    /// Takes the bot's mute off, which leaves the member the permissions every member of the group has.
    fn lift<'a>(&'a self, visit: &'a Visit) -> Step<'a> {
        Box::pin(self.again(visit, move |place, _| match place {
            Place::Held | Place::Away => Some(unmute(visit)),
            _ => None,
        }))
    }

    /// Removes the member, who can join again. One who isn't muted stays, unless `free` says they never were.
    fn kick<'a>(&'a self, visit: &'a Visit, free: bool) -> Step<'a> {
        let (client, chat_id, user_id) = (&visit.client, visit.chat_id, visit.user.id);
        Box::pin(self.again(visit, move |place, before| match place {
            Place::Free if !free => None,
            Place::Free | Place::Held => Some(client.remove_chat_member(chat_id, user_id).into_future()),
            // It bans and then unbans: when only the second failed, they would stay out for good.
            Place::Banned if before => Some(client.unban_chat_member(chat_id, user_id).into_future()),
            Place::Away => Some(unmute(visit)),
            _ => None,
        }))
    }

    /// Puts back a ban until `until` that the bot's mute took the place of.
    fn ban<'a>(&'a self, visit: &'a Visit, until: i32) -> Step<'a> {
        // Telegram reads an end that is too near as "forever".
        let until = if until == 0 { 0 } else { until.max((now(&visit.client) + 60) as i32) };
        Box::pin(self.again(visit, move |place, _| match place {
            Place::Held | Place::Away => {
                let ban = visit.client.ban_chat_member(visit.chat_id, visit.user.id);
                Some(ban.until_date(until).into_future())
            }
            _ => None,
        }))
    }

    /// Someone pressed one of the buttons.
    async fn pressed(self: Arc<Self>, query: CallbackQuery) -> Result<()> {
        let texts = &self.settings;
        let alert = |text: &str| query.answer().text(text).alert();
        let (Some((user_id, token, place)), Some(chat)) = (parse(&query.data), query.chat()) else {
            return query.answer().await;
        };
        if query.from_user.id != user_id {
            return alert(&texts.not_yours).await;
        }
        let verdict = self.judge(chat.id, token, place, &query);
        match verdict {
            Verdict::Right => query.answer().await,
            Verdict::Wrong => alert(&texts.wrong).await,
            Verdict::Failed => alert(&texts.failed).await,
            Verdict::Outdated => alert(&texts.outdated).await,
            // Their task answers it.
            Verdict::Unknown => Ok(()),
        }
    }

    /// Decides on a press by the member the button names. The first that settles it closes the question.
    fn judge(self: &Arc<Self>, chat_id: i64, token: u32, place: usize, query: &CallbackQuery) -> Verdict {
        let user = &query.from_user;
        let mut state = self.lock();
        let Some(member) = state.get(chat_id, user.id) else {
            let visit = Visit { client: query.client().clone(), chat_id, user: user.clone(), wake: Arc::default() };
            // Whatever happens to them from now on is newer than a join of 0.
            let started = self.start(&mut state, visit, 0, None, Some(query.clone()));
            return if started { Verdict::Unknown } else { Verdict::Outdated };
        };
        let answer = match member.question {
            Some((asked, answer)) if asked == token && member.event < Some(Event::Failed) => answer,
            _ => return Verdict::Outdated,
        };
        let right = answer == place;
        if !right && !member.tried {
            member.tried = true;
            return Verdict::Wrong;
        }
        member.question = None;
        state.tell(chat_id, user.id, if right { Event::Right } else { Event::Failed });
        if right { Verdict::Right } else { Verdict::Failed }
    }

    /// Ends the tasks that only wait for an answer, and waits for those in the middle of something. `run` waits for
    /// this without a limit of its own.
    async fn finish(&self, client: &Client) {
        let mut running = {
            let mut state = self.lock();
            state.stopping = true;
            state.chats.values().flat_map(HashMap::values).for_each(|member| member.wake.notify_one());
            std::mem::take(&mut state.running)
        };
        let deadline = *client.0.stop_deadline.lock().unwrap_or_else(PoisonError::into_inner);
        let grace = deadline.map_or(Instant::now(), |deadline| deadline.min(Instant::now())) + STOP_GRACE;
        let _ = timeout_at(grace, async { while running.join_next().await.is_some() {} }).await;
        // One cut off between a ban and its unban would leave the member out for good.
        running.detach_all();
        self.lock().stopping = false;
    }
}

/// The Unix time by Telegram's clock.
fn now(client: &Client) -> i64 {
    let here = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    here + client.session().seen_offset()
}

/// Whether Telegram said no: then nothing was done, and asking again changes nothing. Any other error leaves open
/// whether the request worked.
fn refused(error: &Error) -> bool {
    matches!(error, Error::Rpc(rpc) if (400..=420).contains(&rpc.code)) && !error.is_flood_wait()
}

fn unmute(visit: &Visit) -> Step<'_> {
    visit.client.restrict_chat_member(visit.chat_id, visit.user.id, ChatPermissions::ALL).into_future()
}

async fn place(visit: &Visit) -> Result<Place> {
    let member = look_up(&visit.client, visit.chat_id, visit.user.id).await?;
    let me = own_id(&visit.client);
    let ours = member.restricted_by.as_ref().is_none_or(|by| by.id == me);
    Ok(match member.status {
        ChatMemberStatus::Member => Place::Free,
        ChatMemberStatus::Restricted if ours && member.is_member => Place::Held,
        ChatMemberStatus::Restricted if ours => Place::Away,
        ChatMemberStatus::Banned if ours => Place::Banned,
        _ => Place::Settled,
    })
}

/// The member as Telegram has them now. Boxed for its size, since most steps start with it.
fn look_up(
    client: &Client,
    chat_id: i64,
    user_id: i64,
) -> Pin<Box<dyn Future<Output = Result<ChatMember>> + Send + '_>> {
    Box::pin(client.get_chat_member(chat_id, user_id))
}

/// Whether the button pressed is on a question this bot asked before a restart and nobody settled since. Settled ones
/// are deleted, and the data in a press can be made up, so what counts is the button on the message itself.
async fn is_open(query: &CallbackQuery, chat_id: i64) -> Result<bool> {
    let Some(message) = query.message().await? else { return Ok(false) };
    let Some(ReplyMarkup::Inline(keyboard)) = message.reply_markup() else { return Ok(false) };
    let pressed = |button: &InlineKeyboardButton| match &button.action {
        InlineAction::Callback(data) => *data == query.data,
        _ => false,
    };
    if !keyboard.rows.iter().flatten().any(pressed) {
        return Ok(false);
    }
    let client = query.client();
    let member = look_up(client, chat_id, query.from_user.id).await?;
    Ok(member.is_member && is_ours(client, &member))
}

/// Whether Telegram names this bot as the one who muted the member. An administrator's own mute stays, and so does
/// one of nobody knows whom, as every mute is in Bot API mode.
fn is_ours(client: &Client, member: &ChatMember) -> bool {
    let me = own_id(client);
    member.status == ChatMemberStatus::Restricted && member.restricted_by.as_ref().is_some_and(|by| by.id == me)
}

/// Whether `by`, who added others, is an administrator. A bot always is: a member can't be one that adds people, and
/// Telegram names a bot of its own for an anonymous administrator.
async fn is_admin(client: &Client, chat_id: i64, by: &User) -> Result<bool> {
    Ok(by.is_bot || look_up(client, chat_id, by.id).await?.is_in(MemberQuery::Admin))
}

fn own_id(client: &Client) -> i64 {
    client.0.me.lock().unwrap_or_else(PoisonError::into_inner).id
}

/// The member's id, the question's token and the button's place in callback data, if it has the shape of ours.
fn parse(data: &str) -> Option<(i64, u32, usize)> {
    let mut parts = data.strip_prefix(PREFIX)?.split(':');
    let user_id = parts.next()?.parse().ok()?;
    let token = u32::from_str_radix(parts.next()?, 16).ok()?;
    let place = parts.next()?.parse::<usize>().ok().filter(|&place| place < BUTTONS)?;
    parts.next().is_none().then_some((user_id, token, place))
}

/// Picks `BUTTONS` of `count` emojis, in random order, and the place of the one to press. `count` is at least
/// `BUTTONS`, which `Captcha::check` made sure of.
fn draw(count: usize) -> (Vec<usize>, usize) {
    let mut picked: Vec<usize> = (0..count).collect();
    for place in 0..BUTTONS {
        picked.swap(place, place + below(count - place));
    }
    picked.truncate(BUTTONS);
    (picked, below(BUTTONS))
}

/// A random number below `limit`, which isn't 0.
fn below(limit: usize) -> usize {
    (u64::from_le_bytes(random()) % limit as u64) as usize
}
