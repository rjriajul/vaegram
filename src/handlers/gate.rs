use std::any::Any;
use std::fmt;
use std::sync::Arc;

use super::middleware::{Mw, Next, UpdateContext, middleware};
use super::{Data, Routed, UpdateKind};
use crate::Client;
use crate::dispatcher::Entities;
use crate::enums::ChatType;
use crate::errors::Result;
use crate::filters::Facts;
use crate::raw::{base, types};
use crate::types::{CallbackQuery, EphemeralMessage, Message};

/// A gate as the dispatcher keeps it.
pub(crate) type GateFn = Arc<dyn Fn(&mut Glance<'_>) -> Gate + Send + Sync>;

/// What a [`Setup::gate`](crate::plugins::Setup::gate) decides about an update.
pub struct Gate(pub(crate) Verdict);

pub(crate) enum Verdict {
    Pass,
    Keep,
    Check(Mw),
    Answer(Mw),
}

impl Gate {
    /// The update goes on: to the next gate, then to the handlers.
    pub fn pass() -> Self {
        Gate(Verdict::Pass)
    }

    /// The update ends here: no handler gets it, `on_unhandled_update` included, and nothing more is done for it.
    pub fn keep() -> Self {
        Gate(Verdict::Keep)
    }

    /// Runs `f` around the handlers for this update alone, as an
    /// [`outer_middleware`](crate::plugins::Setup::outer_middleware) would run, for when the decision has to wait on
    /// something or the update needs an answer. Only this costs the update its parsing and a task.
    pub fn check<F, Fut>(f: F) -> Self
    where
        F: Fn(UpdateContext, Next) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        Gate(Verdict::Check(middleware(f)))
    }

    /// Ends the update here as [`keep`](Self::keep) does, but runs `f` with it first, to answer it: a button press, or
    /// a notice. The gates after this one aren't asked. As with [`check`](Self::check), only this costs the update its
    /// parsing and a task. When an earlier gate's `check` keeps the update, `f` doesn't run.
    pub fn answer<F, Fut>(f: F) -> Self
    where
        F: Fn(UpdateContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        Gate(Verdict::Answer(middleware(move |ctx, _| f(ctx))))
    }
}

impl fmt::Debug for Gate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.0 {
            Verdict::Pass => "Gate::pass",
            Verdict::Keep => "Gate::keep",
            Verdict::Check(_) => "Gate::check",
            Verdict::Answer(_) => "Gate::answer",
        })
    }
}

/// An update as a [`Setup::gate`](crate::plugins::Setup::gate) sees it. A message or a button press is read straight
/// from what Telegram sent, before anything is parsed.
pub struct Glance<'a> {
    client: &'a Client,
    kind: UpdateKind,
    facts: &'a Facts<'a>,
    chat_id: Option<i64>,
    user_id: Option<i64>,
    message_id: Option<i32>,
    outgoing: bool,
    message: Option<&'a types::Message>,
    event: Option<&'a (dyn Any + Send + Sync)>,
    /// The chats a message that isn't parsed yet came with.
    entities: Option<&'a Entities>,
    /// Whether a parsed message is in a channel's direct messages.
    direct: bool,
    /// Whether a parsed button press came through a business connection; one that isn't parsed yet never did.
    business_press: bool,
    data: Data,
}

impl<'a> Glance<'a> {
    /// A message that isn't parsed yet.
    pub(crate) fn message(
        client: &'a Client,
        kind: UpdateKind,
        facts: &'a Facts<'a>,
        raw: &'a base::Message,
        entities: &'a Entities,
    ) -> Self {
        let (message_id, outgoing, message) = match raw {
            base::Message::Message(m) => (Some(m.id), m.out, Some(&**m)),
            base::Message::MessageService(m) => (Some(m.id), m.out, None),
            base::Message::MessageEmpty(_) => (None, false, None),
        };
        Glance { outgoing, message, entities: Some(entities), ..Glance::of(client, kind, facts, message_id) }
    }

    /// A button press that isn't parsed yet.
    pub(crate) fn press(client: &'a Client, facts: &'a Facts<'a>, raw: &types::UpdateBotCallbackQuery) -> Self {
        Glance::of(client, UpdateKind::CallbackQuery, facts, Some(raw.msg_id))
    }

    fn of(client: &'a Client, kind: UpdateKind, facts: &'a Facts<'a>, message_id: Option<i32>) -> Self {
        Glance {
            client,
            kind,
            facts,
            chat_id: Some(facts.chat_id).filter(|&id| id != 0),
            user_id: Some(facts.sender_id).filter(|&id| id > 0),
            message_id,
            outgoing: false,
            message: None,
            event: None,
            entities: None,
            direct: false,
            business_press: false,
            data: Data::default(),
        }
    }

    /// An update that is parsed already.
    pub(crate) fn parsed<T: Routed>(client: &'a Client, kind: UpdateKind, facts: &'a Facts<'a>, item: &'a T) -> Self {
        let event: &(dyn Any + Send + Sync) = item;
        let message = event.downcast_ref::<Message>();
        // `event` is empty for these two however they came, so a gate never works by luck of the order.
        let hidden = message.is_some() || kind == UpdateKind::CallbackQuery;
        let ephemeral = || event.downcast_ref::<EphemeralMessage>().is_some_and(|m| m.outgoing);
        let press = event.downcast_ref::<CallbackQuery>();
        Glance {
            client,
            kind,
            facts,
            chat_id: item.chat_id(),
            user_id: item.user_id(),
            message_id: item.message_id(),
            outgoing: message.map_or_else(ephemeral, |m| m.outgoing),
            message: message.filter(|m| m.service.is_none()).map(|m| &*m.raw),
            event: (!hidden).then_some(event),
            entities: None,
            direct: message.is_some_and(|m| m.chat.is_direct_messages),
            business_press: press.is_some_and(|press| press.business_connection_id().is_some()),
            data: Data::default(),
        }
    }

    pub(crate) fn into_data(self) -> Data {
        self.data
    }

    /// The client that received the update.
    pub fn client(&self) -> &'a Client {
        self.client
    }

    /// The route the update is on.
    pub fn kind(&self) -> UpdateKind {
        self.kind
    }

    /// Bot-API style id of the update's chat.
    pub fn chat_id(&self) -> Option<i64> {
        self.chat_id
    }

    /// The type of the update's chat, where the update tells it.
    pub fn chat_type(&self) -> Option<ChatType> {
        self.facts.chat
    }

    /// Whether the update is a message or a button press in a chat of a connected business account, not in one of the
    /// bot's own.
    pub fn is_business(&self) -> bool {
        self.business_press || matches!(self.kind, UpdateKind::BusinessMessage | UpdateKind::EditedBusinessMessage)
    }

    /// Whether the message was sent in a channel's direct messages, whose [`chat_type`](Self::chat_type) is a
    /// supergroup.
    pub fn is_direct_messages(&self) -> bool {
        match self.entities.and_then(|entities| entities.chats.get(&self.facts.chat_id)) {
            Some(base::Chat::Channel(chat)) => chat.monoforum,
            Some(base::Chat::ChannelForbidden(chat)) => chat.monoforum,
            _ => self.direct,
        }
    }

    /// Bot-API style id of the user who caused the update.
    pub fn user_id(&self) -> Option<i64> {
        self.user_id
    }

    /// [`user_id`](Self::user_id), or the id of the chat a message was written as: a channel, or the group itself for
    /// an anonymous admin.
    pub fn sender_id(&self) -> Option<i64> {
        self.user_id.or(Some(self.facts.sender_id).filter(|&id| id != 0))
    }

    /// Id of the message the update is about.
    pub fn message_id(&self) -> Option<i32> {
        self.message_id
    }

    /// The message's text or caption, or an inline query; for a rich message, the plain text of its blocks. Empty
    /// when there is none.
    pub fn text(&self) -> &'a str {
        self.facts.text
    }

    /// What the pressed button carries. Empty for other updates.
    pub fn callback_data(&self) -> &'a [u8] {
        self.facts.data
    }

    /// The album a message is part of.
    pub fn media_group_id(&self) -> Option<i64> {
        self.message.and_then(|m| m.grouped_id)
    }

    /// Whether the message was sent by the client's own account.
    pub fn is_outgoing(&self) -> bool {
        self.outgoing
    }

    /// Whether the message is a service message: a join, a pin, a payment and the like.
    pub fn is_service(&self) -> bool {
        self.facts.service.is_some()
    }

    /// Whether the message is a post in a channel.
    pub fn is_channel_post(&self) -> bool {
        self.message.is_some_and(|m| m.post)
    }

    /// Whether Telegram itself copied the message from the channel linked to the group.
    pub fn is_automatic_forward(&self) -> bool {
        let Some(base::MessageFwdHeader::MessageFwdHeader(h)) = self.message.and_then(|m| m.fwd_from.as_ref()) else {
            return false;
        };
        self.facts.chat == Some(ChatType::Supergroup)
            && matches!(h.from_id, Some(base::Peer::PeerChannel(_)))
            && h.saved_from_peer == h.from_id
            && h.channel_post.is_some()
            && h.saved_from_msg_id == h.channel_post
    }

    /// The update's event, when it is a `T`: for every kind but messages and button presses, which aren't parsed yet.
    pub fn event<T: 'static>(&self) -> Option<&'a T> {
        self.event.and_then(|event| event.downcast_ref())
    }

    /// Provides `value` to the update's handlers and middleware, which take it as a [`Dep<V>`](super::Dep).
    pub fn provide<V: Send + Sync + 'static>(&mut self, value: V) {
        self.data.insert(value);
    }
}

impl fmt::Debug for Glance<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Glance")
            .field("kind", &self.kind)
            .field("chat_id", &self.chat_id)
            .field("user_id", &self.user_id)
            .finish_non_exhaustive()
    }
}
