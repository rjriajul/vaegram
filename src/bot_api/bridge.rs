//! The bridge of a client in Bot API mode ([`ClientBuilder::bot_api`](crate::ClientBuilder::bot_api)): the session
//! hands it each TL request a friendly method makes, it sends the Bot API method that does the same and answers with
//! the TL the friendly method reads back. Answers are partly made up: see [`super::convert`].

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::hash::Hash;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use super::BotApi;
use super::client::invalid;
use super::convert::{self, Peers, int};
use super::raw::types as bot;
use crate::errors::{Error, Result};
use crate::raw::{Deserializable, Identifiable, Serializable, base, functions as f, types};
use crate::session::internals::now;
use crate::session::{Incoming, Responder};
use crate::utils::{CHANNEL_OFFSET, channel_id_of, get_channel_id, get_peer, get_peer_id, input_peer_id};

// One module per group of Bot API methods; each answers the TL requests of its group, `None` for any other.
mod bots;
mod chats;
pub(super) mod messages;

/// How many message ids of private chats and basic groups the bridge remembers the chat of, for deletes.
const SEEN_CHATS: usize = 4096;
/// How many of the bot's messages the bridge remembers to be ones with a caption, for edits.
const CAPTIONED: usize = 4096;
/// How many replied messages the bridge keeps, as the Bot API sent them along with the messages replying to them.
const CARRIED_REPLIES: usize = 1024;
/// How many button presses in a topic the bridge keeps the topic of.
const PRESSED_TOPICS: usize = 1024;
/// How many forwards that failed partway the bridge keeps, for the retry to go on with.
const PARTIAL_FORWARDS: usize = 64;
/// How many chats of one request are looked up at once.
const LOOKUPS: usize = 8;

const WITHOUT_UPDATES: u32 = <f::InvokeWithoutUpdates<()> as Identifiable>::CONSTRUCTOR_ID;
const WITH_BUSINESS: u32 = <f::InvokeWithBusinessConnection<()> as Identifiable>::CONSTRUCTOR_ID;
const GET_USERS: u32 = <f::users::GetUsers as Identifiable>::CONSTRUCTOR_ID;
const GET_FULL_USER: u32 = <f::users::GetFullUser as Identifiable>::CONSTRUCTOR_ID;
const GET_STATE: u32 = <f::updates::GetState as Identifiable>::CONSTRUCTOR_ID;
const GET_DIFFERENCE: u32 = <f::updates::GetDifference as Identifiable>::CONSTRUCTOR_ID;
const SEND_MESSAGE: u32 = <f::messages::SendMessage as Identifiable>::CONSTRUCTOR_ID;
const EDIT_MESSAGE: u32 = <f::messages::EditMessage as Identifiable>::CONSTRUCTOR_ID;
const DELETE_MESSAGES: u32 = <f::messages::DeleteMessages as Identifiable>::CONSTRUCTOR_ID;
const DELETE_CHANNEL_MESSAGES: u32 = <f::channels::DeleteMessages as Identifiable>::CONSTRUCTOR_ID;
const FORWARD_MESSAGES: u32 = <f::messages::ForwardMessages as Identifiable>::CONSTRUCTOR_ID;
const SET_CALLBACK_ANSWER: u32 = <f::messages::SetBotCallbackAnswer as Identifiable>::CONSTRUCTOR_ID;
const SET_INLINE_RESULTS: u32 = <f::messages::SetInlineBotResults as Identifiable>::CONSTRUCTOR_ID;
const SET_TYPING: u32 = <f::messages::SetTyping as Identifiable>::CONSTRUCTOR_ID;
const GET_CHATS: u32 = <f::messages::GetChats as Identifiable>::CONSTRUCTOR_ID;
const GET_CHANNELS: u32 = <f::channels::GetChannels as Identifiable>::CONSTRUCTOR_ID;
const GET_FULL_CHAT: u32 = <f::messages::GetFullChat as Identifiable>::CONSTRUCTOR_ID;
const GET_FULL_CHANNEL: u32 = <f::channels::GetFullChannel as Identifiable>::CONSTRUCTOR_ID;
const UPDATE_PINNED: u32 = <f::messages::UpdatePinnedMessage as Identifiable>::CONSTRUCTOR_ID;
const UNPIN_ALL: u32 = <f::messages::UnpinAllMessages as Identifiable>::CONSTRUCTOR_ID;
const SET_COMMANDS: u32 = <f::bots::SetBotCommands as Identifiable>::CONSTRUCTOR_ID;

/// A request a client in Bot API mode can't make: its TL method, or a part of it, has no Bot API counterpart in
/// vaegram yet. It comes inside `Error::Other`; [`Error::downcast_ref`] reads it back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unsupported(&'static str);

impl Unsupported {
    /// The TL method, or the part of a request, with no counterpart.
    pub fn what(&self) -> &'static str {
        self.0
    }
}

impl fmt::Display for Unsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} isn't available over the Bot API yet", self.0)
    }
}

impl std::error::Error for Unsupported {}

pub(crate) fn unsupported(what: &'static str) -> Error {
    Error::other(Unsupported(what))
}

/// What a client in Bot API mode talks through: the HTTP client, the queue `getUpdates` feeds, and what the bridge
/// keeps between requests.
pub(crate) struct Transport {
    pub(crate) api: BotApi,
    pub(crate) updates: mpsc::Sender<Incoming>,
    /// Where an update the Bot API sent but this client can't read is reported, as the MTProto side reports one.
    pub(crate) events: Arc<crate::session::Events>,
    /// One past the last update handed on, queued or skipped: the offset the next `getUpdates` asks from, once the
    /// dispatcher took the queue. Kept here, not in a poll, so a `run` that stopped with updates still queued, or
    /// taken but not yet confirmed to Telegram, is picked up by the next `run` without any update coming twice.
    pub(crate) handed: AtomicI64,
    /// The offset of the last `getUpdates` Telegram answered: it won't send the updates below it again.
    pub(crate) confirmed: AtomicI64,
    /// The ids of the updates queued since the dispatcher last had the whole queue, oldest first.
    pub(crate) queued: Mutex<VecDeque<i64>>,
    /// What ended the last poll for good, such as a revoked token, for `run` to return.
    pub(crate) failed: Mutex<Option<Error>>,
    me: AtomicI64,
    /// TL's `messages.deleteMessages` names no chat: ids outside channels are unique per account, and the Bot API
    /// wants the chat, so the bridge remembers it for the messages it saw.
    chats: Mutex<Latest<i32, i64, SEEN_CHATS>>,
    /// The Bot API sends a replied message only along with the reply, and has no way to read it later, so the bridge
    /// keeps it under the reply's chat and id.
    replies: Mutex<Latest<(i64, i32), Arc<Carried>, CARRIED_REPLIES>>,
    /// Whether the bot's message with this chat and id takes an edit of its caption, not of its text: TL has one
    /// edit for both, the Bot API refuses the wrong one, and asking for that first would cost a request every time.
    captioned: Mutex<Latest<(i64, i32), bool, CAPTIONED>>,
    /// The query id and topic of the last button presses in a topic, oldest first.
    pressed: Mutex<VecDeque<(i64, i32)>>,
    /// The forwards that failed partway, oldest first.
    partial: Mutex<VecDeque<PartialForward>>,
}

/// What a forward of several messages had sent when one of them failed. The Bot API takes them one by one, so a retry
/// of the request, known by its first `random_id`, goes on after these instead of sending them again.
struct PartialForward {
    random_id: i64,
    updates: Vec<base::Update>,
    peers: Peers,
}

/// A replied message the Bot API sent along with the message replying to it, converted as an update's message is,
/// with the users and chats it names.
pub(crate) struct Carried {
    pub(crate) message: types::Message,
    pub(crate) users: Vec<base::User>,
    pub(crate) chats: Vec<base::Chat>,
}

/// A map of at most `N` keys, the oldest forgotten first.
struct Latest<K, V, const N: usize> {
    by_key: HashMap<K, V>,
    order: VecDeque<K>,
}

impl<K, V, const N: usize> Default for Latest<K, V, N> {
    fn default() -> Self {
        Latest { by_key: HashMap::new(), order: VecDeque::new() }
    }
}

impl<K: Copy + Eq + Hash, V: Clone, const N: usize> Latest<K, V, N> {
    fn insert(&mut self, key: K, value: V) {
        if self.by_key.insert(key, value).is_none() {
            self.order.push_back(key);
            if self.order.len() > N {
                if let Some(oldest) = self.order.pop_front() {
                    self.by_key.remove(&oldest);
                }
            }
        }
    }

    fn get(&self, key: K) -> Option<V> {
        self.by_key.get(&key).cloned()
    }
}

impl Transport {
    pub(crate) fn new(api: BotApi, updates: mpsc::Sender<Incoming>, events: Arc<crate::session::Events>) -> Transport {
        Transport {
            api,
            updates,
            events,
            handed: AtomicI64::new(0),
            confirmed: AtomicI64::new(0),
            queued: Mutex::default(),
            failed: Mutex::new(None),
            me: AtomicI64::new(0),
            chats: Mutex::default(),
            replies: Mutex::default(),
            captioned: Mutex::default(),
            pressed: Mutex::default(),
            partial: Mutex::default(),
        }
    }

    /// The bot's own id, 0 until `getMe` answered.
    pub(crate) fn me(&self) -> i64 {
        self.me.load(Ordering::Relaxed)
    }

    /// Remembers the chat of a message outside channels, so a delete can name it, and which messages of the bot have
    /// a caption, so an edit asks for that. A channel post doesn't say whose it is.
    pub(crate) fn saw(&self, message: &types::Message) {
        let chat = get_peer_id(&message.peer_id);
        let file = matches!(
            message.media,
            Some(base::MessageMedia::MessageMediaPhoto(_) | base::MessageMedia::MessageMediaDocument(_))
        );
        if file && (message.out || message.post) {
            self.set_captioned(chat, message.id, true);
        }
        if chat > -CHANNEL_OFFSET {
            self.chats.lock().unwrap_or_else(PoisonError::into_inner).insert(message.id, chat);
        }
    }

    fn chat_of(&self, id: i32) -> Option<i64> {
        self.chats.lock().unwrap_or_else(PoisonError::into_inner).get(id)
    }

    fn set_captioned(&self, chat_id: i64, id: i32, captioned: bool) {
        self.captioned.lock().unwrap_or_else(PoisonError::into_inner).insert((chat_id, id), captioned);
    }

    fn is_captioned(&self, chat_id: i64, id: i32) -> bool {
        self.captioned.lock().unwrap_or_else(PoisonError::into_inner).get((chat_id, id)).unwrap_or(false)
    }

    /// Keeps the replied message the Bot API sent along with `m`, for `reply_to_message()` of the message `m` is.
    pub(crate) fn carry(&self, m: &bot::Message) {
        let Some(replied) = m.reply_to_message.as_deref() else { return };
        let mut peers = Peers::new(self.me());
        let message = convert::message(replied.clone(), &mut peers);
        let carried = Arc::new(Carried { message, users: peers.users, chats: peers.chats });
        let key = (m.chat.id, int(m.message_id));
        self.replies.lock().unwrap_or_else(PoisonError::into_inner).insert(key, carried);
    }

    /// The replied message kept for message `id` of `chat_id`, if the Bot API sent one along with it.
    pub(crate) fn carried(&self, chat_id: i64, id: i32) -> Option<Arc<Carried>> {
        self.replies.lock().unwrap_or_else(PoisonError::into_inner).get((chat_id, id))
    }

    /// Keeps the topic of the message a button was pressed on, for `message_thread_id()` of the press: the TL update
    /// has no field for it.
    pub(crate) fn press(&self, q: &bot::CallbackQuery) {
        let Some(bot::MaybeInaccessibleMessage::Message(m)) = &q.message else { return };
        // A reply thread of a supergroup has an id too, without being a topic.
        let topic = m.message_thread_id.filter(|_| m.is_topic_message.unwrap_or(false));
        let (Some(topic), Ok(id)) = (topic, q.id.parse::<i64>()) else { return };
        let mut pressed = self.pressed.lock().unwrap_or_else(PoisonError::into_inner);
        if pressed.len() == PRESSED_TOPICS {
            pressed.pop_front();
        }
        pressed.push_back((id, int(topic)));
    }

    /// The topic kept for the button press with this query id, if it was in one.
    pub(crate) fn pressed_topic(&self, query_id: i64) -> Option<i32> {
        let pressed = self.pressed.lock().unwrap_or_else(PoisonError::into_inner);
        pressed.iter().rev().find(|(id, _)| *id == query_id).map(|&(_, topic)| topic)
    }

    async fn call(&self, method: &str, body: Value) -> Result<Value> {
        self.api.call(method, &body).await
    }

    /// [`call`](Self::call) with the answer read as `T`, which names only the fields the bridge uses.
    async fn ask<T: DeserializeOwned>(&self, method: &str, body: Value) -> Result<T> {
        self.api.call(method, &body).await
    }

    fn chat_id(&self, peer: &base::InputPeer) -> Result<i64> {
        input_peer_id(peer, self.me()).ok_or(Error::InvalidArgument("the request names no chat"))
    }

    /// Answers one TL request with the bytes of its TL answer.
    async fn answer(&self, name: &'static str, body: &[u8]) -> Result<Vec<u8>> {
        let mut body = body;
        // What a client sends while updates are off comes wrapped; the bridge answers the call inside.
        while constructor(body) == Some(WITHOUT_UPDATES) {
            body = body.get(4..).unwrap_or_default();
        }
        match constructor(body) {
            Some(GET_USERS) => self.get_users(f::users::GetUsers::from_bytes(body)?).await,
            Some(GET_FULL_USER) => {
                let r = f::users::GetFullUser::from_bytes(body)?;
                let id = convert::input_user_id(&r.id, self.me()).ok_or(Error::InvalidArgument("no such user"))?;
                self.get_full(id).await
            }
            Some(GET_STATE) => {
                Ok(types::updates::State { pts: 0, qts: 0, date: int(now()), seq: 0, unread_count: 0 }.to_bytes())
            }
            // Updates come from `getUpdates`, unnumbered, so there is never a gap to fill.
            Some(GET_DIFFERENCE) => Ok(types::updates::DifferenceEmpty { date: int(now()), seq: 0 }.to_bytes()),
            Some(SEND_MESSAGE) => self.send_message(f::messages::SendMessage::from_bytes(body)?, None).await,
            Some(EDIT_MESSAGE) => self.edit_message(f::messages::EditMessage::from_bytes(body)?, None).await,
            Some(DELETE_MESSAGES) => {
                let r = f::messages::DeleteMessages::from_bytes(body)?;
                self.delete_messages(r.id, None, r.revoke).await
            }
            Some(DELETE_CHANNEL_MESSAGES) => {
                let r = f::channels::DeleteMessages::from_bytes(body)?;
                self.delete_messages(r.id, Some(channel_chat_id(&r.channel)?), true).await
            }
            Some(FORWARD_MESSAGES) => self.forward_messages(f::messages::ForwardMessages::from_bytes(body)?).await,
            Some(SET_CALLBACK_ANSWER) => {
                self.answer_callback_query(f::messages::SetBotCallbackAnswer::from_bytes(body)?).await
            }
            Some(SET_INLINE_RESULTS) => {
                self.answer_inline_query(f::messages::SetInlineBotResults::from_bytes(body)?).await
            }
            Some(SET_TYPING) => self.send_chat_action(f::messages::SetTyping::from_bytes(body)?, None).await,
            Some(GET_CHATS) => {
                let ids = f::messages::GetChats::from_bytes(body)?.id.into_iter().map(i64::wrapping_neg).collect();
                self.get_chats(ids).await
            }
            Some(GET_CHANNELS) => {
                let r = f::channels::GetChannels::from_bytes(body)?;
                self.get_chats(r.id.iter().filter_map(|c| channel_chat_id(c).ok()).collect()).await
            }
            Some(GET_FULL_CHAT) => {
                self.get_full(f::messages::GetFullChat::from_bytes(body)?.chat_id.wrapping_neg()).await
            }
            Some(GET_FULL_CHANNEL) => {
                self.get_full(channel_chat_id(&f::channels::GetFullChannel::from_bytes(body)?.channel)?).await
            }
            Some(UPDATE_PINNED) => self.pin(f::messages::UpdatePinnedMessage::from_bytes(body)?, None).await,
            Some(UNPIN_ALL) => self.unpin_all(f::messages::UnpinAllMessages::from_bytes(body)?).await,
            Some(SET_COMMANDS) => self.set_commands(f::bots::SetBotCommands::from_bytes(body)?).await,
            Some(id) => {
                // Sends and edits of text through a business connection are the core's; the groups answer the rest
                // of what comes wrapped, each reading the wrapper itself.
                let core = if id == WITH_BUSINESS { self.answer_business_core(body).await } else { None };
                if let Some(answer) = core {
                    return answer;
                }
                if let Some(answer) = self.answer_chats(id, body).await {
                    return answer;
                }
                if let Some(answer) = self.answer_messages(id, body).await {
                    return answer;
                }
                if let Some(answer) = self.answer_bots(id, body).await {
                    return answer;
                }
                Err(unsupported(name))
            }
            None => Err(unsupported(name)),
        }
    }

    /// What comes inside `invokeWithBusinessConnection` and the core maps (sends and edits of text, chat actions,
    /// pins), sent with the connection's `business_connection_id`; `None` for any other request inside, or a wrapper
    /// that can't be read, which the groups then get as it came.
    async fn answer_business_core(&self, body: &[u8]) -> Option<Result<Vec<u8>>> {
        let (connection, inner) = business_call(body).ok()?;
        self.business_core(constructor(inner)?, inner, &connection).await.transpose()
    }

    async fn business_core(&self, id: u32, body: &[u8], connection: &str) -> Result<Option<Vec<u8>>> {
        let business = Some(connection);
        Ok(Some(match id {
            SEND_MESSAGE => self.send_message(f::messages::SendMessage::from_bytes(body)?, business).await?,
            EDIT_MESSAGE => self.edit_message(f::messages::EditMessage::from_bytes(body)?, business).await?,
            SET_TYPING => self.send_chat_action(f::messages::SetTyping::from_bytes(body)?, business).await?,
            UPDATE_PINNED => self.pin(f::messages::UpdatePinnedMessage::from_bytes(body)?, business).await?,
            _ => return Ok(None),
        }))
    }

    /// `InputUserSelf` is `getMe`; any other user is looked up with `getChat`, and left out when Telegram says it
    /// doesn't know it, as Telegram leaves out a user it doesn't know. Any other refusal fails the request.
    async fn get_users(&self, r: f::users::GetUsers) -> Result<Vec<u8>> {
        let me = self.me();
        let other = |user: &base::InputUser| match user {
            base::InputUser::InputUserSelf => None,
            user => convert::input_user_id(user, me),
        };
        let mut found = self.find_chats(r.id.iter().filter_map(other).collect()).await?.into_iter();
        let mut users = Vec::with_capacity(r.id.len());
        for user in &r.id {
            if matches!(user, base::InputUser::InputUserSelf) {
                users.push(self.get_me().await?);
            } else if other(user).is_some() {
                users.extend(found.next().flatten().map(|chat| convert::chat_user(&chat, true)));
            }
        }
        Ok(users.to_bytes())
    }

    /// The bot's own user. `getMe` answers a `BotFullInfo` in 10.5, whose capability flags the friendly `User`
    /// exposes for bots; every one is read so none is lost.
    async fn get_me(&self) -> Result<base::User> {
        #[derive(Deserialize)]
        struct Me {
            id: i64,
            #[serde(default)]
            is_bot: bool,
            #[serde(default)]
            first_name: String,
            last_name: Option<String>,
            username: Option<String>,
            #[serde(default)]
            active_usernames: Option<Vec<String>>,
            #[serde(default)]
            inline_query_placeholder: Option<String>,
            #[serde(default)]
            can_join_groups: bool,
            #[serde(default)]
            can_read_all_group_messages: bool,
            #[serde(default)]
            supports_guest_queries: bool,
            #[serde(default)]
            supports_join_request_queries: bool,
            #[serde(default)]
            supports_inline_queries: bool,
            #[serde(default)]
            can_connect_to_business: bool,
            #[serde(default)]
            has_main_web_app: bool,
            #[serde(default)]
            has_topics_enabled: bool,
            #[serde(default)]
            allows_users_to_create_topics: bool,
            #[serde(default)]
            has_topic_sidebar: bool,
            #[serde(default)]
            can_manage_bots: bool,
            #[serde(default)]
            needs_inline_query_location: bool,
        }
        let me: Me = self.ask("getMe", json!({})).await?;
        self.me.store(me.id, Ordering::Relaxed);
        let mut user = types::User::new(me.id);
        user.is_self = true;
        user.bot = me.is_bot;
        user.bot_inline_geo = me.needs_inline_query_location;
        // `bot` and `bot_info_version` share flag 14: a bot without a version would be read back 4 bytes short.
        user.bot_info_version = me.is_bot.then_some(1);
        user.access_hash = Some(0);
        user.first_name = Some(me.first_name);
        user.last_name = me.last_name;
        // A bot with several names sends its active ones in the list; the single `username` may be absent.
        let active_usernames = me.active_usernames.unwrap_or_default();
        if !active_usernames.is_empty() {
            user.usernames = Some(
                active_usernames
                    .iter()
                    .map(|username| {
                        let u = types::Username {
                            editable: false,
                            active: true,
                            deletable: false,
                            expired: false,
                            username: username.clone(),
                        };
                        base::Username::Username(u.into())
                    })
                    .collect(),
            );
        }
        user.username = me.username.or_else(|| active_usernames.first().cloned());
        // The friendly `User` reads every capability from TL's bot flags, so the Bot API's names are mapped onto them.
        user.bot_nochats = me.is_bot && !me.can_join_groups;
        user.bot_chat_history = me.can_read_all_group_messages;
        user.bot_guestchat = me.supports_guest_queries;
        user.bot_guard = me.supports_join_request_queries;
        // The default placeholder is sent as nothing; the friendly flag only asks whether one is set at all.
        user.bot_inline_placeholder =
            me.supports_inline_queries.then(|| me.inline_query_placeholder.clone().unwrap_or_default());
        user.bot_business = me.can_connect_to_business;
        user.bot_has_main_app = me.has_main_web_app;
        user.bot_can_manage_bots = me.can_manage_bots;
        user.bot_forum_view = me.has_topics_enabled;
        user.bot_forum_can_manage_topics = me.allows_users_to_create_topics;
        user.bot_forum_sidebar = me.has_topic_sidebar;
        Ok(base::User::User(Box::new(user)))
    }

    /// [`find_chat`] for each of `ids`, a few at once, as the Bot API looks up one a request; the answers come in the
    /// order of `ids`.
    async fn find_chats(&self, ids: Vec<i64>) -> Result<Vec<Option<bot::Chat>>> {
        if let [id] = ids[..] {
            return Ok(vec![find_chat(&self.api, id).await?]);
        }
        let mut found = vec![None; ids.len()];
        let mut waiting = ids.into_iter().enumerate();
        let mut lookups = JoinSet::new();
        loop {
            for (at, id) in waiting.by_ref().take(LOOKUPS - lookups.len()) {
                let api = self.api.clone();
                lookups.spawn(async move { (at, find_chat(&api, id).await) });
            }
            // The first refusal fails the request, and dropping the set ends the lookups still out.
            let Some(done) = lookups.join_next().await else { return Ok(found) };
            let (at, chat) = done.map_err(Error::other)?;
            found[at] = chat?;
        }
    }

    async fn get_chats(&self, ids: Vec<i64>) -> Result<Vec<u8>> {
        let found = self.find_chats(ids).await?;
        let chats = found.iter().flatten().filter_map(|c| convert::chat(c, true)).collect();
        Ok(types::messages::Chats { chats }.to_bytes())
    }

    /// The full user or chat `getChat` describes: its bio or description, pinned message and slow mode. The rest
    /// of the TL full types is left empty.
    async fn get_full(&self, chat_id: i64) -> Result<Vec<u8>> {
        #[derive(Deserialize)]
        struct Extra {
            bio: Option<String>,
            description: Option<String>,
            pinned_message: Option<bot::MessageId>,
            slow_mode_delay: Option<i64>,
        }
        let value = self.call("getChat", json!({ "chat_id": chat_id })).await?;
        let chat = bot::Chat::deserialize(&value).map_err(invalid)?;
        let extra = Extra::deserialize(&value).map_err(invalid)?;
        let pinned = extra.pinned_message.map(|m| int(m.message_id));
        let notify = base::PeerNotifySettings::PeerNotifySettings(Box::default());
        if chat_id > 0 {
            let settings = base::PeerSettings::PeerSettings(Box::default());
            let mut full = types::UserFull::new(chat_id, settings, notify, 0);
            full.about = extra.bio;
            full.pinned_msg_id = pinned;
            let full_user = base::UserFull::UserFull(Box::new(full));
            let users = vec![convert::chat_user(&chat, true)];
            return Ok(types::users::UserFull { full_user, chats: Vec::new(), users }.to_bytes());
        }
        let about = extra.description.unwrap_or_default();
        let full_chat = if chat_id > -CHANNEL_OFFSET {
            let id = chat_id.wrapping_neg();
            let forbidden = types::ChatParticipantsForbidden { chat_id: id, self_participant: None };
            let participants = base::ChatParticipants::ChatParticipantsForbidden(Box::new(forbidden));
            let mut full = types::ChatFull::new(id, about, participants, notify);
            full.pinned_msg_id = pinned;
            base::ChatFull::ChatFull(Box::new(full))
        } else {
            let photo = base::Photo::PhotoEmpty(types::PhotoEmpty { id: 0 });
            let id = channel_id_of(chat_id);
            let mut full = types::ChannelFull::new(id, about, 0, 0, 0, photo, notify, Vec::new(), 0);
            full.pinned_msg_id = pinned;
            full.slowmode_seconds = extra.slow_mode_delay.map(int);
            base::ChatFull::ChannelFull(Box::new(full))
        };
        let chats = convert::chat(&chat, true).into_iter().collect();
        Ok(types::messages::ChatFull { full_chat, chats, users: Vec::new() }.to_bytes())
    }

    async fn send_message(&self, r: f::messages::SendMessage, business: Option<&str>) -> Result<Vec<u8>> {
        if r.schedule_date.is_some() {
            return Err(unsupported("scheduled messages"));
        }
        if r.send_as.is_some() || r.quick_reply_shortcut.is_some() || r.rich_message.is_some() {
            return Err(unsupported("sending as another chat, quick replies or rich messages"));
        }
        if r.allow_paid_stars.is_some() || r.suggested_post.is_some() {
            return Err(unsupported("paid messages and suggested posts"));
        }
        let me = self.me();
        let mut body = Map::new();
        body.insert("chat_id".into(), self.chat_id(&r.peer)?.into());
        if let Some(id) = business {
            body.insert("business_connection_id".into(), id.into());
        }
        body.insert("text".into(), r.message.into());
        if let Some(list) = &r.entities {
            body.insert("entities".into(), convert::entities_json(list, me));
        }
        if r.no_webpage || r.invert_media {
            let preview = json!({ "is_disabled": r.no_webpage, "show_above_text": r.invert_media });
            body.insert("link_preview_options".into(), preview);
        }
        options(&mut body, r.silent, r.noforwards, r.allow_paid_floodskip);
        if let Some(reply) = &r.reply_to {
            reply_parameters(&mut body, reply, me)?;
        }
        if let Some(markup) = &r.reply_markup {
            body.insert("reply_markup".into(), convert::markup_json(markup, me)?);
        }
        if let Some(effect) = r.effect {
            body.insert("message_effect_id".into(), effect.to_string().into());
        }
        let sent = self.ask("sendMessage", Value::Object(body)).await?;
        Ok(self.sent(sent, false))
    }

    /// No text and no media is `editMessageReplyMarkup`; text is `editMessageText`, or `editMessageCaption` when
    /// the message is known to be a media one or turns out to be, as the Bot API keeps the two apart. Media other
    /// than a link preview goes to [`edit_media`](Self::edit_media): live locations, checklists and closed polls. A
    /// rich message goes to [`edit_rich`](Self::edit_rich).
    async fn edit_message(&self, mut r: f::messages::EditMessage, business: Option<&str>) -> Result<Vec<u8>> {
        if r.media.as_ref().is_some_and(|media| !matches!(media, base::InputMedia::InputMediaWebPage(_))) {
            return Ok(self.edit_media(r, business).await?.to_bytes());
        }
        if r.schedule_date.is_some() || r.quick_reply_shortcut_id.is_some() {
            return Err(unsupported("editing scheduled or quick reply messages"));
        }
        if let Some(rich) = r.rich_message.take() {
            return self.edit_rich(r, rich, business).await;
        }
        let me = self.me();
        let mut body = Map::new();
        if let Some(id) = business {
            body.insert("business_connection_id".into(), id.into());
        }
        let chat_id = self.chat_id(&r.peer)?;
        body.insert("chat_id".into(), chat_id.into());
        body.insert("message_id".into(), r.id.into());
        if let Some(markup) = &r.reply_markup {
            body.insert("reply_markup".into(), convert::markup_json(markup, me)?);
        }
        let page = match &r.media {
            Some(base::InputMedia::InputMediaWebPage(page)) => Some(page),
            _ => None,
        };
        let Some(text) = r.message else {
            let edited = self.ask("editMessageReplyMarkup", Value::Object(body)).await?;
            return Ok(self.sent(edited, true));
        };
        let mut caption = body.clone();
        caption.insert("caption".into(), text.clone().into());
        if let Some(list) = &r.entities {
            caption.insert("caption_entities".into(), convert::entities_json(list, me));
        }
        if r.invert_media {
            caption.insert("show_caption_above_media".into(), true.into());
        }
        let caption = Value::Object(caption);
        if self.is_captioned(chat_id, r.id) {
            match self.api.call("editMessageCaption", &caption).await {
                // Not one after all: asked for as text, as a message nothing is known of.
                Err(Error::Rpc(e)) if e.name == "THERE_IS_NO_CAPTION_IN_THE_MESSAGE_TO_EDIT" => {
                    self.set_captioned(chat_id, r.id, false);
                }
                edited => return Ok(self.sent(edited?, true)),
            }
        }
        body.insert("text".into(), text.into());
        if let Some(list) = &r.entities {
            body.insert("entities".into(), convert::entities_json(list, me));
        }
        let mut preview = Map::new();
        if r.no_webpage {
            preview.insert("is_disabled".into(), true.into());
        }
        if let Some(page) = page {
            preview.insert("url".into(), page.url.clone().into());
            preview.insert("prefer_large_media".into(), page.force_large_media.into());
            preview.insert("prefer_small_media".into(), page.force_small_media.into());
        }
        if r.invert_media {
            preview.insert("show_above_text".into(), true.into());
        }
        if !preview.is_empty() {
            body.insert("link_preview_options".into(), Value::Object(preview));
        }
        match self.ask("editMessageText", Value::Object(body)).await {
            Ok(edited) => Ok(self.sent(edited, true)),
            Err(Error::Rpc(e)) if e.name == "THERE_IS_NO_TEXT_IN_THE_MESSAGE_TO_EDIT" => {
                let edited = self.api.call("editMessageCaption", &caption).await?;
                self.set_captioned(chat_id, r.id, true);
                Ok(self.sent(edited, true))
            }
            Err(e) => Err(e),
        }
    }

    /// `chat` for a channel's messages; other ids name their chat only through the messages the bridge saw. The Bot
    /// API has no "only for me" delete, so a request that didn't ask for everyone fails outside channels.
    async fn delete_messages(&self, ids: Vec<i32>, chat: Option<i64>, revoke: bool) -> Result<Vec<u8>> {
        let mut by_chat: Vec<(i64, Vec<i32>)> = Vec::new();
        for id in ids {
            let chat = match chat.or_else(|| self.chat_of(id)) {
                Some(chat) => chat,
                None => {
                    return Err(Error::InvalidArgument(
                        "over the Bot API, only messages this client saw can be deleted outside channels",
                    ));
                }
            };
            // A channel's delete always goes for everyone, whatever the flag; any other chat can only be deleted
            // for everyone, so a request that asked for less is refused before anything is sent.
            if !revoke && chat > -CHANNEL_OFFSET {
                return Err(unsupported("deleting messages only for this account"));
            }
            match by_chat.iter_mut().find(|(known, _)| *known == chat) {
                Some((_, ids)) => ids.push(id),
                None => by_chat.push((chat, vec![id])),
            }
        }
        for (chat_id, message_ids) in by_chat {
            self.call("deleteMessages", json!({ "chat_id": chat_id, "message_ids": message_ids })).await?;
        }
        Ok(types::messages::AffectedMessages { pts: 0, pts_count: 0 }.to_bytes())
    }

    /// `delete_messages` for a chat the caller named: one `deleteMessages`. A client in Bot API mode has no MTProto
    /// ids to read the chat from, and the caller's chat is the only one the ids can belong to.
    pub(crate) async fn delete_in_chat(&self, chat_id: i64, message_ids: &[i32]) -> Result<()> {
        self.call("deleteMessages", json!({ "chat_id": chat_id, "message_ids": message_ids })).await?;
        Ok(())
    }

    /// One `forwardMessage` per message, or `copyMessage` when the author is dropped. A copy comes back as its id
    /// only, so its TL message holds no more than that.
    async fn forward_messages(&self, r: f::messages::ForwardMessages) -> Result<Vec<u8>> {
        if r.schedule_date.is_some() || r.send_as.is_some() || r.quick_reply_shortcut.is_some() {
            return Err(unsupported("scheduled forwards, forwards as another chat or to quick replies"));
        }
        if r.reply_to.is_some() && !r.drop_author {
            return Err(unsupported("forwards that reply to a message"));
        }
        if r.allow_paid_stars.is_some() || r.suggested_post.is_some() {
            return Err(unsupported("paid messages and suggested posts"));
        }
        let me = self.me();
        let to = self.chat_id(&r.to_peer)?;
        let mut common = Map::new();
        common.insert("chat_id".into(), to.into());
        common.insert("from_chat_id".into(), self.chat_id(&r.from_peer)?.into());
        options(&mut common, r.silent, r.noforwards, r.allow_paid_floodskip);
        if let Some(top) = r.top_msg_id {
            common.insert("message_thread_id".into(), top.into());
        }
        if let Some(reply) = &r.reply_to {
            reply_parameters(&mut common, reply, me)?;
        }
        if let Some(start) = r.video_timestamp {
            common.insert("video_start_timestamp".into(), start.into());
        }
        if let Some(effect) = r.effect {
            common.insert("message_effect_id".into(), effect.to_string().into());
        }
        if r.drop_author && r.drop_media_captions {
            common.insert("remove_caption".into(), true.into());
        }
        let random_id = r.random_id.first().copied().unwrap_or_default();
        let (mut updates, mut peers) = match self.take_partial(random_id) {
            Some(partial) => (partial.updates, partial.peers),
            None => (Vec::with_capacity(r.id.len()), Peers::new(me)),
        };
        for &id in r.id.iter().skip(updates.len()) {
            let mut body = common.clone();
            body.insert("message_id".into(), id.into());
            let raw = match self.forward_message(to, body, r.drop_author, &mut peers).await {
                Ok(raw) => raw,
                Err(error) => {
                    if !updates.is_empty() {
                        self.keep_partial(PartialForward { random_id, updates, peers });
                    }
                    return Err(error);
                }
            };
            self.saw(&raw);
            updates.push(convert::message_update(raw, false));
        }
        Ok(updates_bytes(updates, peers))
    }

    /// Forwards one message, or copies it.
    async fn forward_message(
        &self,
        to: i64,
        body: Map<String, Value>,
        copy: bool,
        peers: &mut Peers,
    ) -> Result<types::Message> {
        if !copy {
            return Ok(convert::message(self.ask("forwardMessage", Value::Object(body)).await?, peers));
        }
        let copied: bot::MessageId = self.ask("copyMessage", Value::Object(body)).await?;
        let mut raw = types::Message::new(int(copied.message_id), get_peer(to), int(now()), String::new());
        raw.out = true;
        Ok(raw)
    }

    fn keep_partial(&self, forward: PartialForward) {
        let mut partial = self.partial.lock().unwrap_or_else(PoisonError::into_inner);
        if partial.len() == PARTIAL_FORWARDS {
            partial.pop_front();
        }
        partial.push_back(forward);
    }

    fn take_partial(&self, random_id: i64) -> Option<PartialForward> {
        let mut partial = self.partial.lock().unwrap_or_else(PoisonError::into_inner);
        let at = partial.iter().position(|p| p.random_id == random_id)?;
        partial.remove(at)
    }

    async fn answer_callback_query(&self, r: f::messages::SetBotCallbackAnswer) -> Result<Vec<u8>> {
        let mut body = Map::new();
        body.insert("callback_query_id".into(), r.query_id.to_string().into());
        if let Some(text) = r.message {
            body.insert("text".into(), text.into());
        }
        if r.alert {
            body.insert("show_alert".into(), true.into());
        }
        if let Some(url) = r.url {
            body.insert("url".into(), url.into());
        }
        if r.cache_time != 0 {
            body.insert("cache_time".into(), r.cache_time.into());
        }
        self.call("answerCallbackQuery", Value::Object(body)).await?;
        Ok(true.to_bytes())
    }

    async fn answer_inline_query(&self, r: f::messages::SetInlineBotResults) -> Result<Vec<u8>> {
        let me = self.me();
        let results = r.results.iter().map(|result| convert::inline_result_json(result, me)).collect::<Result<_>>()?;
        let mut body = Map::new();
        body.insert("inline_query_id".into(), r.query_id.to_string().into());
        body.insert("results".into(), Value::Array(results));
        body.insert("cache_time".into(), r.cache_time.into());
        if r.private {
            body.insert("is_personal".into(), true.into());
        }
        if let Some(offset) = r.next_offset {
            body.insert("next_offset".into(), offset.into());
        }
        let button = match (r.switch_pm, r.switch_webview) {
            (Some(base::InlineBotSwitchPM::InlineBotSwitchPM(pm)), _) => {
                Some(json!({ "text": pm.text, "start_parameter": pm.start_param }))
            }
            (None, Some(base::InlineBotWebView::InlineBotWebView(view))) => {
                Some(json!({ "text": view.text, "web_app": { "url": view.url } }))
            }
            _ => None,
        };
        if let Some(button) = button {
            body.insert("button".into(), button);
        }
        self.call("answerInlineQuery", Value::Object(body)).await?;
        Ok(true.to_bytes())
    }

    async fn send_chat_action(&self, r: f::messages::SetTyping, business: Option<&str>) -> Result<Vec<u8>> {
        use base::SendMessageAction as A;
        let action = match r.action {
            // The Bot API has no cancel: an action ends by itself after 5 seconds or with the next message.
            A::SendMessageCancelAction => return Ok(true.to_bytes()),
            A::SendMessageTypingAction => "typing",
            A::SendMessageRecordVideoAction => "record_video",
            A::SendMessageUploadVideoAction(_) => "upload_video",
            A::SendMessageRecordAudioAction => "record_voice",
            A::SendMessageUploadAudioAction(_) => "upload_voice",
            A::SendMessageUploadPhotoAction(_) => "upload_photo",
            A::SendMessageUploadDocumentAction(_) => "upload_document",
            A::SendMessageGeoLocationAction => "find_location",
            A::SendMessageRecordRoundAction => "record_video_note",
            A::SendMessageUploadRoundAction(_) => "upload_video_note",
            A::SendMessageChooseStickerAction => "choose_sticker",
            _ => return Err(unsupported("this chat action")),
        };
        let mut body = Map::new();
        if let Some(id) = business {
            body.insert("business_connection_id".into(), id.into());
        }
        body.insert("chat_id".into(), self.chat_id(&r.peer)?.into());
        body.insert("action".into(), action.into());
        if let Some(top) = r.top_msg_id {
            body.insert("message_thread_id".into(), top.into());
        }
        self.call("sendChatAction", Value::Object(body)).await?;
        Ok(true.to_bytes())
    }

    /// The service message a pin makes isn't returned by the Bot API, so the answer holds no update.
    async fn pin(&self, r: f::messages::UpdatePinnedMessage, business: Option<&str>) -> Result<Vec<u8>> {
        let mut body = Map::new();
        if let Some(id) = business {
            body.insert("business_connection_id".into(), id.into());
        }
        body.insert("chat_id".into(), self.chat_id(&r.peer)?.into());
        body.insert("message_id".into(), r.id.into());
        if r.unpin {
            self.call("unpinChatMessage", Value::Object(body)).await?;
        } else {
            body.insert("disable_notification".into(), r.silent.into());
            self.call("pinChatMessage", Value::Object(body)).await?;
        }
        Ok(updates_bytes(Vec::new(), Peers::new(self.me())))
    }

    async fn unpin_all(&self, r: f::messages::UnpinAllMessages) -> Result<Vec<u8>> {
        if r.saved_peer_id.is_some() {
            return Err(unsupported("unpinning in saved messages"));
        }
        let chat_id = self.chat_id(&r.peer)?;
        match r.top_msg_id {
            // The General topic has its own method; `unpinAllForumTopicMessages` refuses it.
            Some(1) => {
                self.unpin_all_general_forum_topic_messages(chat_id).await?;
                Value::Null
            }
            Some(topic) => {
                let body = json!({ "chat_id": chat_id, "message_thread_id": topic });
                self.call("unpinAllForumTopicMessages", body).await?
            }
            None => self.call("unpinAllChatMessages", json!({ "chat_id": chat_id })).await?,
        };
        Ok(types::messages::AffectedHistory { pts: 0, pts_count: 0, offset: 0 }.to_bytes())
    }

    async fn set_commands(&self, r: f::bots::SetBotCommands) -> Result<Vec<u8>> {
        use base::BotCommandScope as S;
        let me = self.me();
        let scope = match &r.scope {
            S::BotCommandScopeDefault => json!({ "type": "default" }),
            S::BotCommandScopeUsers => json!({ "type": "all_private_chats" }),
            S::BotCommandScopeChats => json!({ "type": "all_group_chats" }),
            S::BotCommandScopeChatAdmins => json!({ "type": "all_chat_administrators" }),
            S::BotCommandScopePeer(s) => json!({ "type": "chat", "chat_id": self.chat_id(&s.peer)? }),
            S::BotCommandScopePeerAdmins(s) => {
                json!({ "type": "chat_administrators", "chat_id": self.chat_id(&s.peer)? })
            }
            S::BotCommandScopePeerUser(s) => {
                let chat_id = self.chat_id(&s.peer)?;
                let user_id = convert::input_user_id(&s.user_id, me).ok_or(Error::InvalidArgument("no such user"))?;
                json!({ "type": "chat_member", "chat_id": chat_id, "user_id": user_id })
            }
        };
        let commands: Vec<Value> = r
            .commands
            .iter()
            .map(|base::BotCommand::BotCommand(c)| {
                let mut command = json!({ "command": c.command, "description": c.description });
                // Ephemeral commands get replies only the sender sees; leaving the field out makes them ordinary.
                if c.ephemeral {
                    command["is_ephemeral"] = true.into();
                }
                command
            })
            .collect();
        let mut body = Map::new();
        body.insert("commands".into(), commands.into());
        body.insert("scope".into(), scope);
        if !r.lang_code.is_empty() {
            body.insert("language_code".into(), r.lang_code.into());
        }
        self.call("setMyCommands", Value::Object(body)).await?;
        Ok(true.to_bytes())
    }

    /// The TL answer to a send or an edit: the message the Bot API returned, as `Updates`.
    fn sent(&self, message: bot::Message, edit: bool) -> Vec<u8> {
        self.updates(vec![message], edit).to_bytes()
    }

    /// The messages the Bot API returned for a send or an edit, as the `Updates` that tell of them.
    pub(super) fn updates(&self, messages: Vec<bot::Message>, edit: bool) -> types::Updates {
        let mut peers = Peers::new(self.me());
        let update = |message| convert::message_update(self.sent_message(message, &mut peers), edit);
        let updates = messages.into_iter().map(update).collect();
        types::Updates { updates, users: peers.users, chats: peers.chats, date: int(now()), seq: 0 }
    }

    /// One message the Bot API returned, as its TL message, with the users and chats it names added to `peers`. It
    /// and the message it replies to are kept for replies, edits and deletes.
    pub(super) fn sent_message(&self, message: bot::Message, peers: &mut Peers) -> types::Message {
        self.carry(&message);
        let raw = convert::message(message, peers);
        self.saw(&raw);
        raw
    }
}

/// `getChat`, with `None` for a chat Telegram says it doesn't know. Any other refusal, such as a chat the bot isn't a
/// member of, is an error.
async fn find_chat(api: &BotApi, chat_id: i64) -> Result<Option<bot::Chat>> {
    match api.call("getChat", &json!({ "chat_id": chat_id })).await {
        Ok(chat) => Ok(Some(chat)),
        Err(Error::Rpc(e)) if e.code == 400 && matches!(e.name.as_str(), "CHAT_NOT_FOUND" | "USER_NOT_FOUND") => {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// What the session calls with each request of a client in Bot API mode.
pub(crate) fn responder(transport: Arc<Transport>) -> Responder {
    Arc::new(move |name: &'static str, body: Vec<u8>| -> crate::session::Reply {
        let transport = transport.clone();
        Box::pin(async move { transport.answer(name, &body).await })
    })
}

fn constructor(body: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(body.get(..4)?.try_into().ok()?))
}

/// The connection id of an `invokeWithBusinessConnection` and the request inside it, past any
/// `invokeWithoutUpdates`.
fn business_call(body: &[u8]) -> Result<(String, &[u8])> {
    let mut rest = body.get(4..).unwrap_or_default();
    let connection = <String as Deserializable>::deserialize(&mut rest)?;
    while constructor(rest) == Some(WITHOUT_UPDATES) {
        rest = rest.get(4..).unwrap_or_default();
    }
    Ok((connection, rest))
}

fn channel_chat_id(channel: &base::InputChannel) -> Result<i64> {
    match channel {
        base::InputChannel::InputChannel(c) => Ok(get_channel_id(c.channel_id)),
        base::InputChannel::InputChannelFromMessage(c) => Ok(get_channel_id(c.channel_id)),
        base::InputChannel::InputChannelEmpty => Err(Error::InvalidArgument("the request names no channel")),
    }
}

fn updates_bytes(updates: Vec<base::Update>, peers: Peers) -> Vec<u8> {
    types::Updates { updates, users: peers.users, chats: peers.chats, date: int(now()), seq: 0 }.to_bytes()
}

/// The send options TL and the Bot API share.
pub(super) fn options(body: &mut Map<String, Value>, silent: bool, protect: bool, paid: bool) {
    let flags = [("disable_notification", silent), ("protect_content", protect), ("allow_paid_broadcast", paid)];
    for (key, _) in flags.into_iter().filter(|&(_, on)| on) {
        body.insert(key.into(), true.into());
    }
}

/// A reply as the Bot API's `reply_parameters`, with `message_thread_id` for a reply inside a forum topic.
///
/// A plain send to a topic comes as a reply to the topic's id with no `top_msg_id`, which is how MTProto posts in a
/// topic, and goes out as `reply_parameters.message_id` = the topic id: the reply lands in the topic, as it does over
/// MTProto. Only a reply to another message in the topic names the topic as `message_thread_id`.
///
/// A private chat's topic is the exception: Telegram refuses a reply to its id with "message to be replied not
/// found", so a send to it goes out as `message_thread_id` alone. Its id and a replied message's look the same here,
/// so the request marks the topic by naming it as `top_msg_id` too. `body` must hold the `chat_id` by now.
pub(super) fn reply_parameters(body: &mut Map<String, Value>, reply: &base::InputReplyTo, me: i64) -> Result<()> {
    let mut parameters = Map::new();
    match reply {
        base::InputReplyTo::InputReplyToMessage(r) => {
            if r.monoforum_peer_id.is_some() {
                return Err(unsupported("sends in direct messages topics"));
            }
            if r.quote_rich.is_some() {
                return Err(unsupported("rich quotes in replies"));
            }
            parameters.insert("message_id".into(), r.reply_to_msg_id.into());
            if let Some(chat_id) = r.reply_to_peer_id.as_ref().and_then(|peer| input_peer_id(peer, me)) {
                parameters.insert("chat_id".into(), chat_id.into());
            }
            if let Some(quote) = &r.quote_text {
                parameters.insert("quote".into(), quote.clone().into());
            }
            if let Some(list) = &r.quote_entities {
                parameters.insert("quote_entities".into(), convert::entities_json(list, me));
            }
            if let Some(offset) = r.quote_offset {
                parameters.insert("quote_position".into(), offset.into());
            }
            if let Some(task) = r.todo_item_id {
                parameters.insert("checklist_task_id".into(), task.into());
            }
            // A poll option's TL bytes are the Bot API's persistent option id.
            if let Some(option) = &r.poll_option {
                let not_utf8 = Error::InvalidArgument("a poll option id isn't UTF-8");
                parameters.insert("poll_option_id".into(), std::str::from_utf8(option).map_err(|_| not_utf8)?.into());
            }
            if let Some(top) = r.top_msg_id {
                body.insert("message_thread_id".into(), top.into());
                let private = body.get("chat_id").and_then(Value::as_i64).is_some_and(|id| id > 0);
                // With a quote or anything else beside the id, it is a reply.
                if private && top == r.reply_to_msg_id && parameters.len() == 1 {
                    return Ok(());
                }
            }
        }
        // A reply to an ephemeral message names the ephemeral id instead, and must itself be ephemeral.
        base::InputReplyTo::InputReplyToEphemeralMessage(r) => {
            parameters.insert("ephemeral_message_id".into(), r.id.into());
        }
        _ => return Err(unsupported("replies to stories or in direct messages topics")),
    }
    body.insert("reply_parameters".into(), Value::Object(parameters));
    Ok(())
}
