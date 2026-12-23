//! Bot API JSON to the TL Telegram sends an MTProto client, and the TL of requests back to Bot API JSON.
//!
//! What it builds is synthetic: users and chats come as `min`, with no access hash; files carry the ids their
//! `file_id` decodes to; fields the Bot API doesn't carry (pts, views, reactions, ...) stay empty.

use serde_json::{Map, Value, json};

use super::bridge::messages::content;
use super::bridge::unsupported;
use super::raw::types as bot;
use crate::errors::{Error, Result};
use crate::file_id::{FileId, ThumbnailSource};
use crate::raw::{base, types};
use crate::types::{ButtonStyle, ChatPermissions, ChatPrivileges, InlineMessageId};
use crate::utils::{CHANNEL_OFFSET, channel_id_of, get_chat_id, get_peer, input_sticker_set};

/// A Bot API integer as a TL `int`, clamped rather than wrapped.
pub(crate) fn int(value: i64) -> i32 {
    value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// The users and chats an update names, as the TL `users` and `chats` of an `Updates` carry them.
pub(crate) struct Peers {
    me: i64,
    pub(crate) users: Vec<base::User>,
    pub(crate) chats: Vec<base::Chat>,
}

impl Peers {
    /// `me` is the bot's own id: its user is marked as the account itself.
    pub(crate) fn new(me: i64) -> Peers {
        Peers { me, users: Vec::new(), chats: Vec::new() }
    }

    pub(crate) fn user(&mut self, u: &bot::User) {
        if self.has_user(u.id) {
            return;
        }
        let mut user = types::User::new(u.id);
        user.is_self = u.id == self.me;
        user.min = true;
        user.bot = u.is_bot;
        // `bot` and `bot_info_version` share flag 14: a bot without a version would be read back 4 bytes short.
        user.bot_info_version = u.is_bot.then_some(1);
        user.premium = u.is_premium.unwrap_or(false);
        user.first_name = Some(u.first_name.clone());
        user.last_name = u.last_name.clone();
        user.username = u.username.clone();
        user.lang_code = u.language_code.clone();
        self.users.push(base::User::User(Box::new(user)));
    }

    /// A private chat is the user on the other side, who may already be there as a sender with more detail.
    pub(crate) fn chat(&mut self, c: &bot::Chat) {
        match chat(c, false) {
            Some(chat) if !self.chats.iter().any(|known| get_chat_id(known) == Some(c.id)) => self.chats.push(chat),
            Some(_) => {}
            None if self.has_user(c.id) => {}
            None => self.users.push(chat_user(c, false)),
        }
    }

    fn has_user(&self, id: i64) -> bool {
        self.users.iter().any(|u| matches!(u, base::User::User(u) if u.id == id))
    }
}

/// The user behind a private chat. `resolved` gives it an access hash of 0, which the Bot API never needs, so
/// requests can name it; otherwise it is `min`, as a user seen in an update is. The Bot API's `Chat` doesn't say
/// whether the user is a bot, so a bot looked up this way (`getChat`, for `get_users` and `get_chat`) reads back as
/// a person.
pub(crate) fn chat_user(c: &bot::Chat, resolved: bool) -> base::User {
    let mut user = types::User::new(c.id);
    user.min = !resolved;
    user.access_hash = resolved.then_some(0);
    user.first_name = c.first_name.clone();
    user.last_name = c.last_name.clone();
    user.username = c.username.clone();
    base::User::User(Box::new(user))
}

/// The TL chat of a group, supergroup or channel; `None` for a private chat. `resolved` as for [`chat_user`].
pub(crate) fn chat(c: &bot::Chat, resolved: bool) -> Option<base::Chat> {
    if c.id > 0 {
        return None;
    }
    let title = c.title.clone().unwrap_or_default();
    if c.id > -CHANNEL_OFFSET {
        let chat = types::Chat::new(c.id.wrapping_neg(), title, base::ChatPhoto::ChatPhotoEmpty, 0, 0, 0);
        return Some(base::Chat::Chat(Box::new(chat)));
    }
    let mut channel = types::Channel::new(channel_id_of(c.id), title, base::ChatPhoto::ChatPhotoEmpty, 0);
    channel.broadcast = c.r#type == "channel";
    channel.megagroup = !channel.broadcast;
    channel.forum = c.is_forum.unwrap_or(false);
    channel.monoforum = c.is_direct_messages.unwrap_or(false);
    channel.username = c.username.clone();
    channel.min = !resolved;
    channel.access_hash = resolved.then_some(0);
    Some(base::Chat::Channel(Box::new(channel)))
}

/// A message, with the users and chats it names added to `peers`.
pub(crate) fn message(m: bot::Message, peers: &mut Peers) -> types::Message {
    let post = m.chat.r#type == "channel";
    if let Some(from) = &m.from {
        peers.user(from);
    }
    peers.chat(&m.chat);
    if let Some(chat) = &m.sender_chat {
        peers.chat(chat);
    }
    // A channel post has no sender; a message sent on behalf of a chat names the chat.
    let from_id = if post {
        None
    } else if let Some(chat) = &m.sender_chat {
        Some(get_peer(chat.id))
    } else {
        m.from.as_ref().map(|u| get_peer(u.id))
    };
    let out = m.from.as_ref().is_some_and(|u| u.id == peers.me);
    // Files are turned here; places, contacts, dice, polls, checklists and games next to the bridge's sends of them.
    let media = media(&m).or_else(|| content::media(&m, peers));
    let reply_to = reply_header(&m, peers);
    let fwd_from = m.forward_origin.as_ref().map(|origin| fwd_header(origin, peers));
    let via_bot_id = m.via_bot.as_ref().map(|bot| {
        peers.user(bot);
        bot.id
    });
    let (text, entities) = match m.text {
        Some(text) => (text, m.entities),
        None => (m.caption.unwrap_or_default(), m.caption_entities),
    };
    let mut raw = types::Message::new(int(m.message_id), get_peer(m.chat.id), int(m.date), text);
    raw.out = out;
    raw.post = post;
    raw.from_id = from_id;
    raw.media = media;
    raw.reply_to = reply_to;
    raw.fwd_from = fwd_from;
    raw.via_bot_id = via_bot_id;
    raw.entities = entities.map(|list| self::entities(&list, peers)).filter(|list| !list.is_empty());
    raw.reply_markup = m.reply_markup.map(inline_markup);
    raw.edit_date = m.edit_date.map(int);
    raw.grouped_id = m.media_group_id.and_then(|id| id.parse().ok());
    raw.post_author = m.author_signature;
    raw.noforwards = m.has_protected_content.unwrap_or(false);
    raw.offline = m.is_from_offline.unwrap_or(false);
    raw.invert_media = m.show_caption_above_media.unwrap_or(false);
    raw.from_boosts_applied = m.sender_boost_count.map(int);
    raw.from_rank = m.sender_tag;
    raw.effect = m.effect_id.and_then(|id| id.parse().ok());
    raw.paid_message_stars = m.paid_star_count;
    raw
}

/// The update a new or edited message comes in, with a pts of 0: the Bot API numbers nothing, and the dispatcher
/// hands unnumbered updates straight on.
pub(crate) fn message_update(raw: types::Message, edit: bool) -> base::Update {
    numbered(base::Message::Message(Box::new(raw)), edit)
}

/// The update a message of any kind comes in: an ephemeral one, a service one, or a plain one.
fn message_any(m: bot::Message, peers: &mut Peers, edit: bool) -> base::Update {
    if m.ephemeral_message_id.is_some() {
        let message = base::EphemeralMessage::EphemeralMessage(Box::new(ephemeral_message(&m, peers)));
        return if edit {
            base::Update::UpdateEditEphemeralMessage(Box::new(types::UpdateEditEphemeralMessage { message }))
        } else {
            base::Update::UpdateNewEphemeralMessage(Box::new(types::UpdateNewEphemeralMessage { message }))
        };
    }
    match service_message(&m, peers) {
        Some(service) => numbered(base::Message::MessageService(Box::new(service)), edit),
        None => message_update(message(m, peers), edit),
    }
}

/// The update a TL message comes in: a channel message or a chat one, new or edited.
fn numbered(message: base::Message, edit: bool) -> base::Update {
    let channel = match &message {
        base::Message::Message(m) => matches!(m.peer_id, base::Peer::PeerChannel(_)),
        base::Message::MessageService(m) => matches!(m.peer_id, base::Peer::PeerChannel(_)),
        base::Message::MessageEmpty(_) => false,
    };
    match (channel, edit) {
        (false, false) => {
            base::Update::UpdateNewMessage(Box::new(types::UpdateNewMessage { message, pts: 0, pts_count: 0 }))
        }
        (true, false) => base::Update::UpdateNewChannelMessage(Box::new(types::UpdateNewChannelMessage {
            message,
            pts: 0,
            pts_count: 0,
        })),
        (false, true) => {
            base::Update::UpdateEditMessage(Box::new(types::UpdateEditMessage { message, pts: 0, pts_count: 0 }))
        }
        (true, true) => base::Update::UpdateEditChannelMessage(Box::new(types::UpdateEditChannelMessage {
            message,
            pts: 0,
            pts_count: 0,
        })),
    }
}

/// The TL of one `getUpdates` update, for every kind the Bot API names. `None` for a kind whose payload can't be
/// read (an unparsable query id, say) or that this layer has no TL for.
pub(crate) fn update(u: bot::Update, peers: &mut Peers) -> Option<base::Update> {
    if let Some(m) = u.message.or(u.channel_post) {
        return Some(message_any(*m, peers, false));
    }
    if let Some(m) = u.edited_message.or(u.edited_channel_post) {
        return Some(message_any(*m, peers, true));
    }
    if let Some(query) = u.callback_query {
        return callback_query(query, peers);
    }
    if let Some(query) = u.inline_query {
        return inline_query(query, peers);
    }
    if let Some(m) = u.guest_message {
        return guest_message(*m, peers);
    }
    if let Some(r) = u.message_reaction {
        return message_reaction(r, peers);
    }
    if let Some(r) = u.message_reaction_count {
        return Some(message_reaction_count(r, peers));
    }
    if let Some(r) = u.chosen_inline_result {
        return chosen_inline_result(r, peers);
    }
    if let Some(q) = u.widget_query {
        return widget_query(*q, peers);
    }
    if let Some(q) = u.shared_widget_query {
        return shared_widget_query(q, peers);
    }
    if let Some(q) = u.shipping_query {
        return shipping_query(q, peers);
    }
    if let Some(q) = u.pre_checkout_query {
        return pre_checkout_query(q, peers);
    }
    if let Some(p) = u.purchased_paid_media {
        return Some(purchased_paid_media(p, peers));
    }
    if let Some(p) = u.poll {
        return Some(poll(p, peers));
    }
    if let Some(a) = u.poll_answer {
        return Some(poll_answer(a, peers));
    }
    if let Some(c) = u.chat_member.or(u.my_chat_member) {
        return chat_member_change(*c, peers);
    }
    if let Some(r) = u.chat_join_request {
        return Some(chat_join_request(*r, peers));
    }
    if let Some(b) = u.chat_boost {
        return chat_boost(
            &b.chat,
            &b.boost.boost_id,
            b.boost.add_date,
            b.boost.expiration_date,
            &b.boost.source,
            peers,
        );
    }
    if let Some(b) = u.removed_chat_boost {
        return chat_boost(&b.chat, &b.boost_id, b.remove_date, 0, &b.source, peers);
    }
    if let Some(m) = u.managed_bot {
        return Some(managed_bot(m, peers));
    }
    if let Some(s) = u.subscription {
        return subscription(s, peers);
    }
    if let Some(s) = u.stopped_message_generation {
        return Some(message_generation_stopped(s, peers));
    }
    if let Some(connection) = u.business_connection {
        return Some(business_connection(connection, peers));
    }
    if let Some(m) = u.business_message {
        return business_message(*m, peers, false);
    }
    if let Some(m) = u.edited_business_message {
        return business_message(*m, peers, true);
    }
    if let Some(d) = u.deleted_business_messages {
        return Some(deleted_business_messages(d, peers));
    }
    None
}

/// A service message `m` reports, as the TL action an MTProto client would get for it. `None` for a message that
/// reports nothing, which is every other message. A service this layer has no action to fill from the Bot API's
/// fields (a gift, a chat background) comes as a custom action holding the Bot API's name for it, so it is still a
/// service message and never reaches a handler as an empty text.
fn service_message(m: &bot::Message, peers: &mut Peers) -> Option<types::MessageService> {
    let (action, target) = service_action(m, peers)?;
    if let Some(user) = &m.from {
        peers.user(user);
    }
    peers.chat(&m.chat);
    if let Some(chat) = &m.sender_chat {
        peers.chat(chat);
    }
    let mut service = types::MessageService::new(int(m.message_id), get_peer(m.chat.id), int(m.date), action);
    service.out = m.from.as_ref().is_some_and(|user| user.id == peers.me);
    service.post = m.chat.r#type == "channel";
    service.from_id = message_sender(m);
    if let Some(id) = target {
        let header = types::MessageReplyHeader { reply_to_msg_id: Some(int(id)), ..Default::default() };
        service.reply_to = Some(base::MessageReplyHeader::MessageReplyHeader(Box::new(header)));
    }
    Some(service)
}

/// The action of a service message, with the id of the message it is about (a pin's, a poll's, a checklist's, a
/// giveaway's, a suggested post's), which MTProto puts in the reply header.
fn service_action(m: &bot::Message, peers: &mut Peers) -> Option<(base::MessageAction, Option<i64>)> {
    use base::MessageAction as A;
    let only = |action: A| Some((action, None));
    let date = int(m.date);
    if let Some(members) = &m.new_chat_members {
        for user in members {
            peers.user(user);
        }
        let users = members.iter().map(|user| user.id).collect();
        return only(A::MessageActionChatAddUser(Box::new(types::MessageActionChatAddUser { users })));
    }
    if let Some(user) = &m.left_chat_member {
        peers.user(user);
        return only(A::MessageActionChatDeleteUser(types::MessageActionChatDeleteUser { user_id: user.id }));
    }
    if let Some(id) = m.pinned_message.as_ref().and_then(message_id) {
        return Some((A::MessageActionPinMessage, Some(id)));
    }
    if let Some(title) = &m.new_chat_title {
        return only(A::MessageActionChatEditTitle(Box::new(types::MessageActionChatEditTitle {
            title: title.clone(),
        })));
    }
    if let Some(p) = &m.successful_payment {
        return only(A::MessageActionPaymentSentMe(Box::new(types::MessageActionPaymentSentMe {
            recurring_init: p.is_first_recurring.unwrap_or(false),
            recurring_used: p.is_recurring.unwrap_or(false) && !p.is_first_recurring.unwrap_or(false),
            currency: p.currency.clone(),
            total_amount: p.total_amount,
            payload: p.invoice_payload.clone().into_bytes(),
            info: p.order_info.as_ref().map(order_info),
            shipping_option_id: p.shipping_option_id.clone(),
            charge: payment_charge(&p.telegram_payment_charge_id, p.provider_payment_charge_id.clone()),
            subscription_until_date: p.subscription_expiration_date.map(int),
        })));
    }
    if let Some(to) = m.migrate_to_chat_id {
        return only(A::MessageActionChatMigrateTo(types::MessageActionChatMigrateTo {
            channel_id: channel_id_of(to),
        }));
    }
    if let Some(from) = m.migrate_from_chat_id {
        return only(A::MessageActionChannelMigrateFrom(Box::new(types::MessageActionChannelMigrateFrom {
            title: m.chat.title.clone().unwrap_or_default(),
            chat_id: from.checked_neg().unwrap_or(from),
        })));
    }
    if let Some(sizes) = &m.new_chat_photo {
        let photo = photo_object(sizes, date).unwrap_or(base::Photo::PhotoEmpty(types::PhotoEmpty { id: 0 }));
        return only(A::MessageActionChatEditPhoto(Box::new(types::MessageActionChatEditPhoto { photo })));
    }
    if m.delete_chat_photo == Some(true) {
        return only(A::MessageActionChatDeletePhoto);
    }
    let title = || m.chat.title.clone().unwrap_or_default();
    if m.group_chat_created == Some(true) {
        return only(A::MessageActionChatCreate(Box::new(types::MessageActionChatCreate {
            title: title(),
            users: Vec::new(),
        })));
    }
    // The chat's type tells a supergroup's creation from a channel's, as over MTProto.
    if m.supergroup_chat_created == Some(true) || m.channel_chat_created == Some(true) {
        return only(A::MessageActionChannelCreate(Box::new(types::MessageActionChannelCreate { title: title() })));
    }
    if let Some(t) = &m.message_auto_delete_timer_changed {
        let period = int(t.message_auto_delete_time);
        let ttl = types::MessageActionSetMessagesTTL { period, auto_setting_from: None };
        return only(A::MessageActionSetMessagesTTL(Box::new(ttl)));
    }
    if let Some(v) = &m.video_chat_scheduled {
        let scheduled = types::MessageActionGroupCallScheduled { call: no_call(), schedule_date: int(v.start_date) };
        return only(A::MessageActionGroupCallScheduled(Box::new(scheduled)));
    }
    if m.video_chat_started.is_some() {
        return only(A::MessageActionGroupCall(Box::new(types::MessageActionGroupCall {
            call: no_call(),
            duration: None,
        })));
    }
    if let Some(v) = &m.video_chat_ended {
        return only(A::MessageActionGroupCall(Box::new(types::MessageActionGroupCall {
            call: no_call(),
            duration: Some(int(v.duration)),
        })));
    }
    if let Some(v) = &m.video_chat_participants_invited {
        for user in &v.users {
            peers.user(user);
        }
        let users = v.users.iter().map(|user| user.id).collect();
        let invited = types::MessageActionInviteToGroupCall { call: no_call(), users };
        return only(A::MessageActionInviteToGroupCall(Box::new(invited)));
    }
    if let Some(w) = &m.write_access_allowed {
        if let Some(inviter) = &w.inviter {
            peers.user(inviter);
            return only(A::MessageActionBotInvite(types::MessageActionBotInvite { inviter_id: inviter.id }));
        }
        return only(A::MessageActionBotAllowed(Box::new(types::MessageActionBotAllowed {
            attach_menu: w.from_attachment_menu.unwrap_or(false),
            from_request: w.from_request.unwrap_or(false),
            domain: None,
            app: w.web_app_name.as_deref().map(bot_app),
        })));
    }
    if let Some(domain) = &m.connected_website {
        return only(A::MessageActionBotAllowed(Box::new(types::MessageActionBotAllowed {
            attach_menu: false,
            from_request: false,
            domain: Some(domain.clone()),
            app: None,
        })));
    }
    if let Some(shared) = &m.users_shared {
        let peers = shared.users.iter().map(|u| requested_user(u, date)).collect();
        let sent = types::MessageActionRequestedPeerSentMe { button_id: int(shared.request_id), peers };
        return only(A::MessageActionRequestedPeerSentMe(Box::new(sent)));
    }
    if let Some(shared) = &m.chat_shared {
        let peers = vec![requested_chat(shared, date)];
        let sent = types::MessageActionRequestedPeerSentMe { button_id: int(shared.request_id), peers };
        return only(A::MessageActionRequestedPeerSentMe(Box::new(sent)));
    }
    if let Some(p) = &m.proximity_alert_triggered {
        peers.user(&p.traveler);
        peers.user(&p.watcher);
        return only(A::MessageActionGeoProximityReached(Box::new(types::MessageActionGeoProximityReached {
            from_id: get_peer(p.traveler.id),
            to_id: get_peer(p.watcher.id),
            distance: int(p.distance),
        })));
    }
    if let Some(b) = &m.boost_added {
        return only(A::MessageActionBoostApply(types::MessageActionBoostApply { boosts: int(b.boost_count) }));
    }
    if let Some(p) = &m.refunded_payment {
        return only(A::MessageActionPaymentRefunded(Box::new(types::MessageActionPaymentRefunded {
            peer: get_peer(m.chat.id),
            currency: p.currency.clone(),
            total_amount: p.total_amount,
            payload: Some(p.invoice_payload.clone().into_bytes()),
            charge: payment_charge(
                &p.telegram_payment_charge_id,
                p.provider_payment_charge_id.clone().unwrap_or_default(),
            ),
        })));
    }
    if let Some(d) = &m.web_app_data {
        return only(A::MessageActionWebViewDataSentMe(Box::new(types::MessageActionWebViewDataSentMe {
            text: d.button_text.clone(),
            data: d.data.clone(),
        })));
    }
    if let Some(left) = &m.chat_owner_left {
        let Some(owner) = &left.new_owner else { return only(custom("chat_owner_left")) };
        peers.user(owner);
        return only(A::MessageActionNewCreatorPending(types::MessageActionNewCreatorPending {
            new_creator_id: owner.id,
        }));
    }
    if let Some(changed) = &m.chat_owner_changed {
        peers.user(&changed.new_owner);
        let new_creator_id = changed.new_owner.id;
        return only(A::MessageActionChangeCreator(types::MessageActionChangeCreator { new_creator_id }));
    }
    if let Some(done) = &m.checklist_tasks_done {
        let ids = |list: &Option<Vec<i64>>| -> Vec<i32> { list.iter().flatten().map(|&id| int(id)).collect() };
        let action = types::MessageActionTodoCompletions {
            completed: ids(&done.marked_as_done_task_ids),
            incompleted: ids(&done.marked_as_not_done_task_ids),
        };
        let target = done.checklist_message.as_ref().map(|c| c.message_id);
        return Some((A::MessageActionTodoCompletions(Box::new(action)), target));
    }
    if let Some(added) = &m.checklist_tasks_added {
        let list = added
            .tasks
            .iter()
            .map(|task| {
                let title = content::text(&task.text, task.text_entities.as_deref(), peers);
                base::TodoItem::TodoItem(Box::new(types::TodoItem { id: int(task.id), title }))
            })
            .collect();
        let target = added.checklist_message.as_ref().map(|c| c.message_id);
        return Some((A::MessageActionTodoAppendTasks(Box::new(types::MessageActionTodoAppendTasks { list })), target));
    }
    if let Some(c) = &m.community_chat_added {
        let community_id = Some(channel_id_of(c.community.id));
        return only(A::MessageActionChangeCommunity(Box::new(types::MessageActionChangeCommunity { community_id })));
    }
    if m.community_chat_removed.is_some() {
        let removed = types::MessageActionChangeCommunity { community_id: None };
        return only(A::MessageActionChangeCommunity(Box::new(removed)));
    }
    if let Some(c) = &m.community_chat_joined {
        let community_id = channel_id_of(c.community.id);
        return only(A::MessageActionChatJoinedViaCommunity(types::MessageActionChatJoinedViaCommunity {
            community_id,
        }));
    }
    if let Some(p) = &m.direct_message_price_changed {
        return only(A::MessageActionPaidMessagesPrice(Box::new(types::MessageActionPaidMessagesPrice {
            broadcast_messages_allowed: p.are_direct_messages_enabled,
            stars: p.direct_message_star_count.unwrap_or(0),
        })));
    }
    if let Some(p) = &m.paid_message_price_changed {
        return only(A::MessageActionPaidMessagesPrice(Box::new(types::MessageActionPaidMessagesPrice {
            broadcast_messages_allowed: false,
            stars: p.paid_message_star_count,
        })));
    }
    if m.paid_messages_waived.is_some() {
        return only(A::MessageActionNoPaidMessagesTokenUsed);
    }
    if let Some(t) = &m.forum_topic_created {
        return only(A::MessageActionTopicCreate(Box::new(types::MessageActionTopicCreate {
            title_missing: t.is_name_implicit.unwrap_or(false),
            title: t.name.clone(),
            icon_color: int(t.icon_color),
            icon_emoji_id: t.icon_custom_emoji_id.as_deref().and_then(|id| id.parse().ok()),
        })));
    }
    if let Some(t) = &m.forum_topic_edited {
        // An empty emoji id is an icon taken away, which MTProto says with 0.
        let icon_emoji_id =
            t.icon_custom_emoji_id.as_deref().and_then(|id| if id.is_empty() { Some(0) } else { id.parse().ok() });
        return only(topic_edit(t.name.clone(), icon_emoji_id, None, None));
    }
    if m.forum_topic_closed.is_some() {
        return only(topic_edit(None, None, Some(true), None));
    }
    if m.forum_topic_reopened.is_some() {
        return only(topic_edit(None, None, Some(false), None));
    }
    if m.general_forum_topic_hidden.is_some() {
        return only(topic_edit(None, None, None, Some(true)));
    }
    if m.general_forum_topic_unhidden.is_some() {
        return only(topic_edit(None, None, None, Some(false)));
    }
    if let Some(g) = &m.giveaway_created {
        let launch = types::MessageActionGiveawayLaunch { stars: g.prize_star_count };
        return only(A::MessageActionGiveawayLaunch(Box::new(launch)));
    }
    if let Some(g) = &m.giveaway_completed {
        let results = types::MessageActionGiveawayResults {
            stars: g.is_star_giveaway.unwrap_or(false),
            winners_count: int(g.winner_count),
            unclaimed_count: int(g.unclaimed_prize_count.unwrap_or(0)),
        };
        let target = g.giveaway_message.as_ref().map(|g| g.message_id);
        return Some((A::MessageActionGiveawayResults(Box::new(results)), target));
    }
    if let Some(b) = &m.managed_bot_created {
        peers.user(&b.bot);
        return only(A::MessageActionManagedBotCreated(types::MessageActionManagedBotCreated { bot_id: b.bot.id }));
    }
    if let Some(o) = &m.poll_option_added {
        let answer = poll_answer_of(&o.option_persistent_id, &o.option_text, o.option_text_entities.as_deref(), peers);
        let target = o.poll_message.as_ref().and_then(message_id);
        let added = types::MessageActionPollAppendAnswer { answer };
        return Some((A::MessageActionPollAppendAnswer(Box::new(added)), target));
    }
    if let Some(o) = &m.poll_option_deleted {
        let answer = poll_answer_of(&o.option_persistent_id, &o.option_text, o.option_text_entities.as_deref(), peers);
        let target = o.poll_message.as_ref().and_then(message_id);
        let deleted = types::MessageActionPollDeleteAnswer { answer };
        return Some((A::MessageActionPollDeleteAnswer(Box::new(deleted)), target));
    }
    if let Some(s) = &m.suggested_post_approved {
        let target = s.suggested_post_message.as_ref().map(|p| p.message_id);
        let approval = types::MessageActionSuggestedPostApproval {
            rejected: false,
            balance_too_low: false,
            reject_comment: None,
            schedule_date: Some(int(s.send_date)),
            price: s.price.as_ref().map(post_price),
        };
        return Some((A::MessageActionSuggestedPostApproval(Box::new(approval)), target));
    }
    if let Some(s) = &m.suggested_post_approval_failed {
        let target = s.suggested_post_message.as_ref().map(|p| p.message_id);
        let approval = types::MessageActionSuggestedPostApproval {
            rejected: false,
            balance_too_low: true,
            reject_comment: None,
            schedule_date: None,
            price: Some(post_price(&s.price)),
        };
        return Some((A::MessageActionSuggestedPostApproval(Box::new(approval)), target));
    }
    if let Some(s) = &m.suggested_post_declined {
        let target = s.suggested_post_message.as_ref().map(|p| p.message_id);
        let approval = types::MessageActionSuggestedPostApproval {
            rejected: true,
            balance_too_low: false,
            reject_comment: s.comment.clone(),
            schedule_date: None,
            price: None,
        };
        return Some((A::MessageActionSuggestedPostApproval(Box::new(approval)), target));
    }
    if let Some(s) = &m.suggested_post_paid {
        let target = s.suggested_post_message.as_ref().map(|p| p.message_id);
        let price = match &s.star_amount {
            Some(stars) => base::StarsAmount::StarsAmount(Box::new(types::StarsAmount {
                amount: stars.amount,
                nanos: stars.nanostar_amount.map_or(0, int),
            })),
            None => base::StarsAmount::StarsTonAmount(types::StarsTonAmount { amount: s.amount.unwrap_or(0) }),
        };
        let paid = types::MessageActionSuggestedPostSuccess { price };
        return Some((A::MessageActionSuggestedPostSuccess(Box::new(paid)), target));
    }
    if let Some(s) = &m.suggested_post_refunded {
        let target = s.suggested_post_message.as_ref().map(|p| p.message_id);
        let refund = types::MessageActionSuggestedPostRefund { payer_initiated: s.reason == "payment_refunded" };
        return Some((A::MessageActionSuggestedPostRefund(refund), target));
    }
    if let Some(t) = &m.ton_wallet_transfer {
        // The amount comes as a decimal string; one that isn't a number can't fill the TL's.
        let Ok(amount) = t.amount.parse() else { return only(custom("ton_wallet_transfer")) };
        return only(A::MessageActionGramTransfer(Box::new(types::MessageActionGramTransfer {
            comment_encrypted: false,
            amount,
            peer_address: t.peer_address.clone(),
            transaction_id: t.transaction_id.clone(),
            comment: t.comment.clone(),
            onramp_provider_name: None,
        })));
    }
    if m.passport_data.is_some() {
        // The friendly service carries none of the data, which stays encrypted for the bot to read from the JSON.
        let credentials = types::SecureCredentialsEncrypted { data: Vec::new(), hash: Vec::new(), secret: Vec::new() };
        return only(A::MessageActionSecureValuesSentMe(Box::new(types::MessageActionSecureValuesSentMe {
            values: Vec::new(),
            credentials: base::SecureCredentialsEncrypted::SecureCredentialsEncrypted(Box::new(credentials)),
        })));
    }
    let unmapped = [
        (m.gift.is_some(), "gift"),
        (m.unique_gift.is_some(), "unique_gift"),
        (m.gift_upgrade_sent.is_some(), "gift_upgrade_sent"),
        (m.chat_background_set.is_some(), "chat_background_set"),
    ];
    let (_, name) = unmapped.into_iter().find(|&(present, _)| present)?;
    only(custom(name))
}

/// The id of a message the Bot API may know only by its id.
fn message_id(m: &bot::MaybeInaccessibleMessage) -> Option<i64> {
    match m {
        bot::MaybeInaccessibleMessage::Message(p) => Some(p.message_id),
        bot::MaybeInaccessibleMessage::InaccessibleMessage(p) => Some(p.message_id),
        bot::MaybeInaccessibleMessage::Unknown(_) => None,
    }
}

/// A service this layer has no TL action for, named as the Bot API names its field.
fn custom(name: &str) -> base::MessageAction {
    base::MessageAction::MessageActionCustomAction(Box::new(types::MessageActionCustomAction { message: name.into() }))
}

fn payment_charge(id: &str, provider_charge_id: String) -> base::PaymentCharge {
    base::PaymentCharge::PaymentCharge(Box::new(types::PaymentCharge { id: id.into(), provider_charge_id }))
}

/// The Bot API names no video chat in its service messages; what reads them uses only the dates and users.
fn no_call() -> base::InputGroupCall {
    base::InputGroupCall::InputGroupCall(Box::new(types::InputGroupCall { id: 0, access_hash: 0 }))
}

/// The Web App a user allowed the bot from, known by its short name alone.
fn bot_app(short_name: &str) -> base::BotApp {
    base::BotApp::BotApp(Box::new(types::BotApp {
        id: 0,
        access_hash: 0,
        short_name: short_name.into(),
        title: String::new(),
        description: String::new(),
        photo: base::Photo::PhotoEmpty(types::PhotoEmpty { id: 0 }),
        document: None,
        hash: 0,
    }))
}

fn requested_user(u: &bot::SharedUser, date: i32) -> base::RequestedPeer {
    // `first_name` and `last_name` share a flag, so both are set or neither.
    let named = u.first_name.is_some() || u.last_name.is_some();
    base::RequestedPeer::RequestedPeerUser(Box::new(types::RequestedPeerUser {
        user_id: u.user_id,
        first_name: named.then(|| u.first_name.clone().unwrap_or_default()),
        last_name: named.then(|| u.last_name.clone().unwrap_or_default()),
        username: u.username.clone(),
        photo: u.photo.as_deref().and_then(|sizes| photo_object(sizes, date)),
    }))
}

fn requested_chat(c: &bot::ChatShared, date: i32) -> base::RequestedPeer {
    let photo = c.photo.as_deref().and_then(|sizes| photo_object(sizes, date));
    if c.chat_id <= -CHANNEL_OFFSET {
        let channel = types::RequestedPeerChannel {
            channel_id: channel_id_of(c.chat_id),
            title: c.title.clone(),
            username: c.username.clone(),
            photo,
        };
        return base::RequestedPeer::RequestedPeerChannel(Box::new(channel));
    }
    let chat = types::RequestedPeerChat { chat_id: c.chat_id.wrapping_neg(), title: c.title.clone(), photo };
    base::RequestedPeer::RequestedPeerChat(Box::new(chat))
}

fn topic_edit(
    title: Option<String>,
    icon_emoji_id: Option<i64>,
    closed: Option<bool>,
    hidden: Option<bool>,
) -> base::MessageAction {
    let edit = types::MessageActionTopicEdit { title, icon_emoji_id, closed, hidden };
    base::MessageAction::MessageActionTopicEdit(Box::new(edit))
}

/// A poll option as a TL answer, its data the option's persistent id.
fn poll_answer_of(
    id: &str,
    text: &str,
    entities: Option<&[bot::MessageEntity]>,
    peers: &mut Peers,
) -> base::PollAnswer {
    let answer = types::PollAnswer {
        text: content::text(text, entities, peers),
        option: id.into(),
        media: None,
        added_by: None,
        date: None,
    };
    base::PollAnswer::PollAnswer(Box::new(answer))
}

/// A suggested post's price: Telegram Stars, or nanotons for `TON`.
fn post_price(price: &bot::SuggestedPostPrice) -> base::StarsAmount {
    if price.currency == "TON" {
        return base::StarsAmount::StarsTonAmount(types::StarsTonAmount { amount: price.amount });
    }
    base::StarsAmount::StarsAmount(Box::new(types::StarsAmount { amount: price.amount, nanos: 0 }))
}

/// The peer a message came from: none for a channel post, the chat for a message sent on its behalf, else the user.
fn message_sender(m: &bot::Message) -> Option<base::Peer> {
    if m.chat.r#type == "channel" {
        None
    } else if let Some(chat) = &m.sender_chat {
        Some(get_peer(chat.id))
    } else {
        m.from.as_ref().map(|user| get_peer(user.id))
    }
}

/// A message only its receiver sees. `receiver_user` is the bot when the Bot API leaves it out, as an update a bot
/// gets is its own copy.
fn ephemeral_message(m: &bot::Message, peers: &mut Peers) -> types::EphemeralMessage {
    if let Some(user) = &m.from {
        peers.user(user);
    }
    peers.chat(&m.chat);
    if let Some(chat) = &m.sender_chat {
        peers.chat(chat);
    }
    if let Some(user) = &m.receiver_user {
        peers.user(user);
    }
    let media = media(m).or_else(|| content::media(m, peers));
    let (text, entities) = match &m.text {
        Some(text) => (text.clone(), m.entities.clone()),
        None => (m.caption.clone().unwrap_or_default(), m.caption_entities.clone()),
    };
    let from_id = message_sender(m).or_else(|| m.from.as_ref().map(|user| get_peer(user.id)));
    types::EphemeralMessage {
        out: m.from.as_ref().is_some_and(|user| user.id == peers.me),
        welcome_template: false,
        invert_media: m.show_caption_above_media.unwrap_or(false),
        noforwards: m.has_protected_content.unwrap_or(false),
        transcribed: false,
        id: int(m.ephemeral_message_id.unwrap_or(m.message_id)),
        from_id: from_id.unwrap_or_else(|| get_peer(m.chat.id)),
        peer_id: Some(get_peer(m.chat.id)),
        receiver_id: m.receiver_user.as_ref().map_or(peers.me, |user| user.id),
        top_msg_id: m.message_thread_id.map(int),
        date: int(m.date),
        message: text,
        transcription_timestamps: None,
        entities: entities.map(|list| self::entities(&list, peers)).filter(|list| !list.is_empty()),
        media,
        reply_markup: m.reply_markup.clone().map(inline_markup),
        reply_to: reply_header(m, peers),
        rich_message: None,
        chat_instance: None,
        anchor_msg_id: None,
    }
}

/// A guest bot's message in a chat it isn't in. `None` without the guest query id that answering needs.
fn guest_message(mut m: bot::Message, peers: &mut Peers) -> Option<base::Update> {
    let query_id = m.guest_query_id.take()?.parse().ok()?;
    if let Some(user) = &m.guest_bot_caller_user {
        peers.user(user);
    }
    if let Some(chat) = &m.guest_bot_caller_chat {
        peers.chat(chat);
    }
    let caller = m
        .guest_bot_caller_user
        .as_ref()
        .map(|user| get_peer(user.id))
        .or_else(|| m.guest_bot_caller_chat.as_ref().map(|chat| get_peer(chat.id)));
    let reference = m.reply_to_message.take().map(|reply| base::Message::Message(Box::new(message(*reply, peers))));
    let mut raw = message(m, peers);
    raw.guestchat_via_from = caller;
    let update = types::UpdateBotGuestChatQuery {
        query_id,
        message: base::Message::Message(Box::new(raw)),
        reference_messages: reference.map(|reply| vec![reply]),
        qts: 0,
    };
    Some(base::Update::UpdateBotGuestChatQuery(Box::new(update)))
}

/// An inline result a user picked. An inline message id this layer can't decode is left out, as it can't be edited
/// anyway.
fn chosen_inline_result(r: bot::ChosenInlineResult, peers: &mut Peers) -> Option<base::Update> {
    peers.user(&r.from);
    let geo = r.location.map(|l| {
        let point = types::GeoPoint { long: l.longitude, lat: l.latitude, access_hash: 0, accuracy_radius: None };
        base::GeoPoint::GeoPoint(Box::new(point))
    });
    let msg_id = r.inline_message_id.as_deref().and_then(|id| id.parse::<InlineMessageId>().ok()).map(|id| id.0);
    let update = types::UpdateBotInlineSend { user_id: r.from.id, query: r.query, geo, id: r.result_id, msg_id };
    Some(base::Update::UpdateBotInlineSend(Box::new(update)))
}

/// A query from a widget in a message, or in an inline message when the Bot API names one.
fn widget_query(q: bot::WidgetQuery, peers: &mut Peers) -> Option<base::Update> {
    let query_id = q.id.parse().ok()?;
    peers.user(&q.from);
    let (query_type, wallet_card) = widget_query_type(&q.r#type)?;
    let data = q.data.into_bytes();
    if let Some(id) = q.inline_message_id {
        let inline_message_id = id.parse::<InlineMessageId>().ok()?.0;
        let update = types::UpdateInlineBotWidgetQuery {
            query_id,
            query_type,
            user_id: q.from.id,
            inline_message_id,
            chat_instance: q.chat_instance.parse().unwrap_or(0),
            chat_type: q.chat_type.unwrap_or_default(),
            data,
            widget_id: q.widget_id.and_then(|id| id.parse().ok()),
            wallet_card,
        };
        return Some(base::Update::UpdateInlineBotWidgetQuery(Box::new(update)));
    }
    peers.chat(q.chat.as_ref()?);
    let update = types::UpdateBotWidgetQuery {
        query_id,
        query_type,
        user_id: q.from.id,
        peer: get_peer(q.chat.as_ref()?.id),
        msg_id: int(q.message_id?),
        chat_instance: q.chat_instance.parse().unwrap_or(0),
        chat_type: q.chat_type.unwrap_or_default(),
        data,
        widget_id: q.widget_id.and_then(|id| id.parse().ok()),
        wallet_card,
    };
    Some(base::Update::UpdateBotWidgetQuery(Box::new(update)))
}

/// A query from a forwarded copy of a shared widget.
fn shared_widget_query(q: bot::SharedWidgetQuery, peers: &mut Peers) -> Option<base::Update> {
    let query_id = q.id.parse().ok()?;
    peers.user(&q.from);
    let (query_type, wallet_card) = widget_query_type(&q.r#type)?;
    let update = types::UpdateBotWidgetCopyQuery {
        query_id,
        query_type,
        user_id: q.from.id,
        data: q.data.into_bytes(),
        widget_id: q.widget_id.parse().ok()?,
        wallet_card,
    };
    Some(base::Update::UpdateBotWidgetCopyQuery(Box::new(update)))
}

/// The TL query type and wallet card of a widget query. `None` for a kind added to the Bot API after this layer.
fn widget_query_type(kind: &bot::WidgetQueryType) -> Option<(base::WidgetQueryType, Option<base::wallet::Card>)> {
    Some(match kind {
        bot::WidgetQueryType::Data(d) => (
            base::WidgetQueryType::WidgetQueryTypeData(types::WidgetQueryTypeData {
                with_wallet: d.wallet_card.is_some(),
            }),
            d.wallet_card.as_ref().map(wallet_card),
        ),
        bot::WidgetQueryType::SignData(s) => {
            let sign_data = base::DataJSON::DataJSON(Box::new(types::DataJSON { data: s.sign_data.clone() }));
            let query = types::WidgetQueryTypeSignData { wallet: user_wallet(&s.wallet), sign_data };
            (base::WidgetQueryType::WidgetQueryTypeSignData(Box::new(query)), None)
        }
        bot::WidgetQueryType::SentTransaction(s) => {
            let query =
                types::WidgetQueryTypeSentTransaction { wallet: user_wallet(&s.wallet), msg_hash: s.msg_hash.clone() };
            (base::WidgetQueryType::WidgetQueryTypeSentTransaction(Box::new(query)), None)
        }
        bot::WidgetQueryType::Unknown => return None,
    })
}

/// A wallet a widget query names. The two key fields travel together in TL, so a half wallet is dropped.
fn user_wallet(w: &bot::WidgetQueryWallet) -> base::UserWallet {
    let key = w.public_key.as_deref().and_then(hex_bytes);
    let state = w.state_init.as_deref().and_then(crate::utils::base64_decode);
    let (public_key, state_init) = match (key, state) {
        (Some(key), Some(state)) => (Some(key), Some(state)),
        _ => (None, None),
    };
    let wallet = types::UserWallet {
        address: w.address.clone(),
        balance: w.amount.parse().unwrap_or(0),
        public_key,
        state_init,
    };
    base::UserWallet::UserWallet(Box::new(wallet))
}

/// The wallet card of a widget query, without the stickers this layer would need an NFT to draw.
fn wallet_card(card: &bot::TonWalletCard) -> base::wallet::Card {
    let card = types::wallet::Card {
        stickers: None,
        bg_nft_item: None,
        address: card.address.clone(),
        balance: card.amount.parse().unwrap_or(0),
        staked_balance: None,
        monthly_profit: None,
    };
    base::wallet::Card::Card(Box::new(card))
}

/// Hex-encoded bytes, as the Bot API writes a wallet's public key; `None` for anything else.
fn hex_bytes(s: &str) -> Option<Vec<u8>> {
    let digits = s.as_bytes();
    if digits.len() % 2 != 0 {
        return None;
    }
    digits
        .chunks_exact(2)
        .map(|pair| {
            let digit = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
            Some((digit(pair[0])? << 4) | digit(pair[1])?)
        })
        .collect()
}

/// A buyer's shipping address, which the bot answers with shipping options.
fn shipping_query(q: bot::ShippingQuery, peers: &mut Peers) -> Option<base::Update> {
    let query_id = q.id.parse().ok()?;
    peers.user(&q.from);
    let update = types::UpdateBotShippingQuery {
        query_id,
        user_id: q.from.id,
        payload: q.invoice_payload.into_bytes(),
        shipping_address: post_address(&q.shipping_address),
    };
    Some(base::Update::UpdateBotShippingQuery(Box::new(update)))
}

fn post_address(a: &bot::ShippingAddress) -> base::PostAddress {
    let address = types::PostAddress {
        street_line1: a.street_line1.clone(),
        street_line2: a.street_line2.clone(),
        city: a.city.clone(),
        state: a.state.clone(),
        country_iso2: a.country_code.clone(),
        post_code: a.post_code.clone(),
    };
    base::PostAddress::PostAddress(Box::new(address))
}

/// A buyer's confirmation before a payment.
fn pre_checkout_query(q: bot::PreCheckoutQuery, peers: &mut Peers) -> Option<base::Update> {
    let query_id = q.id.parse().ok()?;
    peers.user(&q.from);
    let update = types::UpdateBotPrecheckoutQuery {
        query_id,
        user_id: q.from.id,
        payload: q.invoice_payload.into_bytes(),
        info: q.order_info.as_ref().map(order_info),
        shipping_option_id: q.shipping_option_id,
        currency: q.currency,
        total_amount: q.total_amount,
    };
    Some(base::Update::UpdateBotPrecheckoutQuery(Box::new(update)))
}

fn order_info(o: &bot::OrderInfo) -> base::PaymentRequestedInfo {
    let info = types::PaymentRequestedInfo {
        name: o.name.clone(),
        phone: o.phone_number.clone(),
        email: o.email.clone(),
        shipping_address: o.shipping_address.as_ref().map(post_address),
    };
    base::PaymentRequestedInfo::PaymentRequestedInfo(Box::new(info))
}

fn purchased_paid_media(p: bot::PaidMediaPurchased, peers: &mut Peers) -> base::Update {
    peers.user(&p.from);
    let update = types::UpdateBotPurchasedPaidMedia { user_id: p.from.id, payload: p.paid_media_payload, qts: 0 };
    base::Update::UpdateBotPurchasedPaidMedia(Box::new(update))
}

/// A poll's new state, with the options and votes it carries.
fn poll(p: bot::Poll, peers: &mut Peers) -> base::Update {
    let poll_id = p.id.parse().unwrap_or(0);
    let answers = p
        .options
        .iter()
        .map(|option| {
            let entities = option.text_entities.as_deref().map(|list| self::entities(list, peers)).unwrap_or_default();
            let text = base::TextWithEntities::TextWithEntities(Box::new(types::TextWithEntities {
                text: option.text.clone(),
                entities,
            }));
            let answer = types::PollAnswer {
                text,
                option: option.persistent_id.clone().into_bytes(),
                media: None,
                added_by: None,
                date: option.addition_date.map(int),
            };
            base::PollAnswer::PollAnswer(Box::new(answer))
        })
        .collect();
    let voters = p
        .options
        .iter()
        .enumerate()
        .map(|(index, option)| {
            let correct = p.correct_option_ids.as_ref().is_some_and(|ids| ids.contains(&(index as i64)));
            let voters = types::PollAnswerVoters {
                chosen: false,
                correct,
                option: option.persistent_id.clone().into_bytes(),
                voters: Some(int(option.voter_count)),
                recent_voters: None,
            };
            base::PollAnswerVoters::PollAnswerVoters(Box::new(voters))
        })
        .collect();
    let results = types::PollResults {
        min: false,
        has_unread_votes: false,
        can_view_stats: false,
        results: Some(voters),
        total_voters: Some(int(p.total_voter_count)),
        recent_voters: None,
        solution: p.explanation,
        solution_entities: p.explanation_entities.as_deref().map(|list| self::entities(list, peers)),
        solution_media: None,
    };
    let question_entities = p.question_entities.as_deref().map(|list| self::entities(list, peers)).unwrap_or_default();
    let question = base::TextWithEntities::TextWithEntities(Box::new(types::TextWithEntities {
        text: p.question,
        entities: question_entities,
    }));
    let raw = types::Poll {
        id: poll_id,
        closed: p.is_closed,
        public_voters: !p.is_anonymous,
        multiple_choice: p.allows_multiple_answers,
        quiz: p.r#type == "quiz",
        open_answers: false,
        revoting_disabled: !p.allows_revoting,
        shuffle_answers: false,
        hide_results_until_close: false,
        creator: false,
        subscribers_only: p.members_only,
        question,
        answers,
        close_period: p.open_period.map(int),
        close_date: p.close_date.map(int),
        countries_iso2: p.country_codes,
        hash: 0,
    };
    let update = types::UpdateMessagePoll {
        peer: None,
        msg_id: None,
        top_msg_id: None,
        poll_id,
        poll: Some(base::Poll::Poll(Box::new(raw))),
        results: base::PollResults::PollResults(Box::new(results)),
    };
    base::Update::UpdateMessagePoll(Box::new(update))
}

/// A vote in a poll. A vote the Bot API names no voter for can't be placed, so its peer is the id 0.
fn poll_answer(a: bot::PollAnswer, peers: &mut Peers) -> base::Update {
    let poll_id = a.poll_id.parse().unwrap_or(0);
    let peer = if let Some(user) = &a.user {
        peers.user(user);
        get_peer(user.id)
    } else if let Some(chat) = &a.voter_chat {
        peers.chat(chat);
        get_peer(chat.id)
    } else {
        get_peer(0)
    };
    let update = types::UpdateMessagePollVote {
        poll_id,
        peer,
        options: a.option_persistent_ids.iter().map(|id| id.clone().into_bytes()).collect(),
        positions: a.option_ids.iter().map(|&id| int(id)).collect(),
        qts: 0,
    };
    base::Update::UpdateMessagePollVote(Box::new(update))
}

/// A user's or chat's reactions on a message, before and after.
fn message_reaction(r: bot::MessageReactionUpdated, peers: &mut Peers) -> Option<base::Update> {
    peers.chat(&r.chat);
    let actor = if let Some(user) = &r.user {
        peers.user(user);
        get_peer(user.id)
    } else if let Some(chat) = &r.actor_chat {
        peers.chat(chat);
        get_peer(chat.id)
    } else {
        return None;
    };
    let update = types::UpdateBotMessageReaction {
        peer: get_peer(r.chat.id),
        msg_id: int(r.message_id),
        date: int(r.date),
        actor,
        old_reactions: r.old_reaction.iter().filter_map(reaction).collect(),
        new_reactions: r.new_reaction.iter().filter_map(reaction).collect(),
        qts: 0,
    };
    Some(base::Update::UpdateBotMessageReaction(Box::new(update)))
}

/// The anonymous reaction counts of a message.
fn message_reaction_count(r: bot::MessageReactionCountUpdated, peers: &mut Peers) -> base::Update {
    peers.chat(&r.chat);
    let reactions = r
        .reactions
        .iter()
        .filter_map(|entry| {
            let reaction = reaction(&entry.r#type)?;
            let count = types::ReactionCount { chosen_order: None, reaction, count: int(entry.total_count) };
            Some(base::ReactionCount::ReactionCount(Box::new(count)))
        })
        .collect();
    let update = types::UpdateBotMessageReactions {
        peer: get_peer(r.chat.id),
        msg_id: int(r.message_id),
        date: int(r.date),
        reactions,
        qts: 0,
    };
    base::Update::UpdateBotMessageReactions(Box::new(update))
}

/// A reaction this layer has a TL for.
fn reaction(kind: &bot::ReactionType) -> Option<base::Reaction> {
    Some(match kind {
        bot::ReactionType::Emoji(e) => {
            base::Reaction::ReactionEmoji(Box::new(types::ReactionEmoji { emoticon: e.emoji.clone() }))
        }
        bot::ReactionType::CustomEmoji(c) => base::Reaction::ReactionCustomEmoji(types::ReactionCustomEmoji {
            document_id: c.custom_emoji_id.parse().ok()?,
        }),
        bot::ReactionType::Paid(_) => base::Reaction::ReactionPaid,
        bot::ReactionType::Unknown => return None,
    })
}

/// A member's status change, as a channel's participant update or a basic group's; a private chat's, which the Bot
/// API sends only for a block or unblock, as `updateBotStopped`. `None` for a status this layer has no TL
/// participant for.
fn chat_member_change(c: bot::ChatMemberUpdated, peers: &mut Peers) -> Option<base::Update> {
    peers.user(&c.from);
    peers.chat(&c.chat);
    for member in [&c.old_chat_member, &c.new_chat_member] {
        if let Some(user) = chat_member_user(member) {
            peers.user(user);
        }
    }
    // A private chat has no participant list: a block or unblock is what the Bot API reports here.
    if c.chat.id > 0 {
        let update = types::UpdateBotStopped {
            user_id: c.chat.id,
            date: int(c.date),
            stopped: matches!(c.new_chat_member, bot::ChatMember::Banned(_)),
            qts: 0,
        };
        return Some(base::Update::UpdateBotStopped(Box::new(update)));
    }
    let user_id = chat_member_user(&c.new_chat_member).or_else(|| chat_member_user(&c.old_chat_member))?.id;
    // TL marks a join request with the public-join-requests invite; the Bot API says it with `via_join_request`.
    let invite = c.invite_link.as_ref().map(|link| exported_invite(Some(link))).or_else(|| {
        c.via_join_request.unwrap_or(false).then_some(base::ExportedChatInvite::ChatInvitePublicJoinRequests)
    });
    if c.chat.id > -CHANNEL_OFFSET {
        let update = types::UpdateChatParticipant {
            chat_id: c.chat.id.checked_neg()?,
            date: int(c.date),
            actor_id: c.from.id,
            user_id,
            prev_participant: chat_participant(&c.old_chat_member, int(c.date)),
            new_participant: chat_participant(&c.new_chat_member, int(c.date)),
            invite,
            qts: 0,
        };
        return Some(base::Update::UpdateChatParticipant(Box::new(update)));
    }
    let update = types::UpdateChannelParticipant {
        via_chatlist: c.via_chat_folder_invite_link.unwrap_or(false),
        channel_id: channel_id_of(c.chat.id),
        date: int(c.date),
        actor_id: c.from.id,
        user_id,
        prev_participant: channel_participant(&c.old_chat_member),
        new_participant: channel_participant(&c.new_chat_member),
        invite,
        qts: 0,
    };
    Some(base::Update::UpdateChannelParticipant(Box::new(update)))
}

fn chat_member_user(member: &bot::ChatMember) -> Option<&bot::User> {
    Some(match member {
        bot::ChatMember::Owner(m) => &m.user,
        bot::ChatMember::Administrator(m) => &m.user,
        bot::ChatMember::Member(m) => &m.user,
        bot::ChatMember::Restricted(m) => &m.user,
        bot::ChatMember::Left(m) => &m.user,
        bot::ChatMember::Banned(m) => &m.user,
        bot::ChatMember::Unknown => return None,
    })
}

/// A member of a basic group. A status a basic group can't show as a participant (left, banned) is left out, as a
/// basic group never sends those as a participant change.
fn chat_participant(member: &bot::ChatMember, date: i32) -> Option<base::ChatParticipant> {
    use base::ChatParticipant as P;
    Some(match member {
        bot::ChatMember::Owner(m) => P::ChatParticipantCreator(Box::new(types::ChatParticipantCreator {
            user_id: m.user.id,
            rank: m.custom_title.clone(),
        })),
        bot::ChatMember::Administrator(m) => P::ChatParticipantAdmin(Box::new(types::ChatParticipantAdmin {
            user_id: m.user.id,
            inviter_id: 0,
            date,
            rank: m.custom_title.clone(),
        })),
        bot::ChatMember::Member(m) => P::ChatParticipant(Box::new(types::ChatParticipant {
            user_id: m.user.id,
            inviter_id: 0,
            date,
            rank: m.tag.clone(),
        })),
        bot::ChatMember::Restricted(m) if m.is_member => P::ChatParticipant(Box::new(types::ChatParticipant {
            user_id: m.user.id,
            inviter_id: 0,
            date,
            rank: m.tag.clone(),
        })),
        bot::ChatMember::Restricted(_)
        | bot::ChatMember::Left(_)
        | bot::ChatMember::Banned(_)
        | bot::ChatMember::Unknown => return None,
    })
}

/// A member of a supergroup or channel.
fn channel_participant(member: &bot::ChatMember) -> Option<base::ChannelParticipant> {
    use base::ChannelParticipant as P;
    Some(match member {
        bot::ChatMember::Owner(m) => {
            let creator = types::ChannelParticipantCreator {
                user_id: m.user.id,
                admin_rights: all_privileges().write(),
                rank: m.custom_title.clone(),
            };
            P::ChannelParticipantCreator(Box::new(creator))
        }
        bot::ChatMember::Administrator(m) => {
            let admin = types::ChannelParticipantAdmin {
                can_edit: m.can_be_edited,
                is_self: false,
                user_id: m.user.id,
                inviter_id: None,
                promoted_by: 0,
                date: 0,
                admin_rights: privileges_of(m).write(),
                rank: m.custom_title.clone(),
            };
            P::ChannelParticipantAdmin(Box::new(admin))
        }
        bot::ChatMember::Member(m) => {
            let member = types::ChannelParticipant {
                user_id: m.user.id,
                date: 0,
                subscription_until_date: m.until_date.map(int).filter(|&date| date != 0),
                rank: m.tag.clone(),
            };
            P::ChannelParticipant(Box::new(member))
        }
        bot::ChatMember::Restricted(m) => {
            let rights = permissions_of(m).write(int(m.until_date));
            let mut banned = types::ChannelParticipantBanned::new(
                get_peer(m.user.id),
                0,
                0,
                base::ChatBannedRights::ChatBannedRights(Box::new(rights)),
            );
            banned.left = !m.is_member;
            banned.rank = m.tag.clone();
            P::ChannelParticipantBanned(Box::new(banned))
        }
        bot::ChatMember::Banned(m) => {
            let mut rights = types::ChatBannedRights::new(int(m.until_date));
            rights.view_messages = true;
            let mut banned = types::ChannelParticipantBanned::new(
                get_peer(m.user.id),
                0,
                0,
                base::ChatBannedRights::ChatBannedRights(Box::new(rights)),
            );
            banned.left = true;
            P::ChannelParticipantBanned(Box::new(banned))
        }
        bot::ChatMember::Left(m) => {
            P::ChannelParticipantLeft(Box::new(types::ChannelParticipantLeft { peer: get_peer(m.user.id) }))
        }
        bot::ChatMember::Unknown => return None,
    })
}

fn all_privileges() -> ChatPrivileges {
    ChatPrivileges {
        is_anonymous: true,
        can_manage_chat: true,
        can_delete_messages: true,
        can_manage_video_chats: true,
        can_restrict_members: true,
        can_promote_members: true,
        can_change_info: true,
        can_invite_users: true,
        can_post_stories: true,
        can_edit_stories: true,
        can_delete_stories: true,
        can_post_messages: true,
        can_edit_messages: true,
        can_pin_messages: true,
        can_manage_topics: true,
        can_manage_direct_messages: true,
        can_manage_tags: true,
        can_send_welcome_messages: true,
    }
}

fn privileges_of(m: &bot::ChatMemberAdministrator) -> ChatPrivileges {
    ChatPrivileges {
        is_anonymous: m.is_anonymous,
        can_manage_chat: m.can_manage_chat,
        can_delete_messages: m.can_delete_messages,
        can_manage_video_chats: m.can_manage_video_chats,
        can_restrict_members: m.can_restrict_members,
        can_promote_members: m.can_promote_members,
        can_change_info: m.can_change_info,
        can_invite_users: m.can_invite_users,
        can_post_stories: m.can_post_stories,
        can_edit_stories: m.can_edit_stories,
        can_delete_stories: m.can_delete_stories,
        can_post_messages: m.can_post_messages.unwrap_or(false),
        can_edit_messages: m.can_edit_messages.unwrap_or(false),
        can_pin_messages: m.can_pin_messages.unwrap_or(false),
        can_manage_topics: m.can_manage_topics.unwrap_or(false),
        can_manage_direct_messages: m.can_manage_direct_messages.unwrap_or(false),
        can_manage_tags: m.can_manage_tags.unwrap_or(false),
        can_send_welcome_messages: m.can_send_welcome_messages,
    }
}

fn permissions_of(m: &bot::ChatMemberRestricted) -> ChatPermissions {
    ChatPermissions {
        can_send_messages: m.can_send_messages,
        can_send_audios: m.can_send_audios,
        can_send_documents: m.can_send_documents,
        can_send_photos: m.can_send_photos,
        can_send_videos: m.can_send_videos,
        can_send_video_notes: m.can_send_video_notes,
        can_send_voice_notes: m.can_send_voice_notes,
        can_send_polls: m.can_send_polls,
        can_send_other_messages: m.can_send_other_messages,
        can_add_web_page_previews: m.can_add_web_page_previews,
        can_react_to_messages: m.can_react_to_messages,
        can_edit_tag: m.can_edit_tag,
        can_change_info: m.can_change_info,
        can_invite_users: m.can_invite_users,
        can_pin_messages: m.can_pin_messages,
        can_manage_topics: m.can_manage_topics,
    }
}

/// The invite link of a member change or a join request; a public join-request chat has no link.
fn exported_invite(link: Option<&bot::ChatInviteLink>) -> base::ExportedChatInvite {
    let Some(link) = link else { return base::ExportedChatInvite::ChatInvitePublicJoinRequests };
    let invite = types::ChatInviteExported {
        revoked: link.is_revoked,
        permanent: false,
        request_needed: link.creates_join_request,
        link: link.invite_link.clone(),
        admin_id: link.creator.id,
        date: 0,
        start_date: None,
        expire_date: None,
        usage_limit: None,
        usage: None,
        requested: None,
        subscription_expired: None,
        title: None,
        subscription_pricing: None,
    };
    base::ExportedChatInvite::ChatInviteExported(Box::new(invite))
}

fn chat_join_request(r: bot::ChatJoinRequest, peers: &mut Peers) -> base::Update {
    peers.user(&r.from);
    peers.chat(&r.chat);
    if let Some(link) = &r.invite_link {
        peers.user(&link.creator);
    }
    let update = types::UpdateBotChatInviteRequester {
        peer: get_peer(r.chat.id),
        date: int(r.date),
        user_id: r.from.id,
        about: r.bio.unwrap_or_default(),
        invite: exported_invite(r.invite_link.as_ref()),
        qts: 0,
        query_id: r.query_id.and_then(|id| id.parse().ok()),
    };
    base::Update::UpdateBotChatInviteRequester(Box::new(update))
}

/// A boost added, changed, or removed (with `expires` 0, as the friendly layer reads removal from that).
fn chat_boost(
    chat: &bot::Chat,
    boost_id: &str,
    date: i64,
    expires: i64,
    source: &bot::ChatBoostSource,
    peers: &mut Peers,
) -> Option<base::Update> {
    peers.chat(chat);
    let (gift, giveaway, unclaimed, user, giveaway_msg_id, stars) = match source {
        bot::ChatBoostSource::Premium(s) => {
            peers.user(&s.user);
            (false, false, false, Some(&s.user), None, None)
        }
        bot::ChatBoostSource::GiftCode(s) => {
            peers.user(&s.user);
            (true, false, false, Some(&s.user), None, None)
        }
        bot::ChatBoostSource::Giveaway(s) => {
            if let Some(user) = &s.user {
                peers.user(user);
            }
            (
                false,
                true,
                s.is_unclaimed.unwrap_or(false),
                s.user.as_ref(),
                Some(s.giveaway_message_id),
                s.prize_star_count,
            )
        }
        bot::ChatBoostSource::Unknown => return None,
    };
    let boost = types::Boost {
        gift,
        giveaway,
        unclaimed,
        id: boost_id.to_owned(),
        user_id: user.map(|user| user.id),
        giveaway_msg_id: giveaway_msg_id.map(int),
        date: int(date),
        expires: int(expires),
        used_gift_slug: None,
        multiplier: None,
        stars,
    };
    let update =
        types::UpdateBotChatBoost { peer: get_peer(chat.id), boost: base::Boost::Boost(Box::new(boost)), qts: 0 };
    Some(base::Update::UpdateBotChatBoost(Box::new(update)))
}

fn managed_bot(m: bot::ManagedBotUpdated, peers: &mut Peers) -> base::Update {
    peers.user(&m.user);
    peers.user(&m.bot);
    let update = types::UpdateManagedBot { user_id: m.user.id, bot_id: m.bot.id, qts: 0 };
    base::Update::UpdateManagedBot(Box::new(update))
}

/// A Star subscription's change. `None` for a state this layer has no TL flag for.
fn subscription(s: bot::BotSubscriptionUpdated, peers: &mut Peers) -> Option<base::Update> {
    let (canceled, payment_failed, restored) = match s.state.as_str() {
        "canceled" => (true, false, false),
        "failed" => (false, true, false),
        "active" => (false, false, true),
        _ => return None,
    };
    peers.user(&s.user);
    let update = types::UpdateBotStarsSubscription {
        canceled,
        payment_failed,
        restored,
        user_id: s.user.id,
        payload: s.invoice_payload.into_bytes(),
        qts: 0,
    };
    Some(base::Update::UpdateBotStarsSubscription(Box::new(update)))
}

/// A stopped streamed draft, which travels as the stop-draft typing action in the private chat.
fn message_generation_stopped(g: bot::MessageGenerationStopped, peers: &mut Peers) -> base::Update {
    peers.chat(&g.chat);
    let action = types::SendMessageStopDraftAction { random_id: g.draft_id };
    let update = types::UpdateUserTyping {
        user_id: g.chat.id,
        top_msg_id: g.message_thread_id.map(int),
        action: base::SendMessageAction::SendMessageStopDraftAction(action),
    };
    base::Update::UpdateUserTyping(Box::new(update))
}

fn deleted_business_messages(d: bot::BusinessMessagesDeleted, peers: &mut Peers) -> base::Update {
    peers.chat(&d.chat);
    let update = types::UpdateBotDeleteBusinessMessage {
        connection_id: d.business_connection_id,
        peer: get_peer(d.chat.id),
        messages: d.message_ids.into_iter().map(int).collect(),
        qts: 0,
    };
    base::Update::UpdateBotDeleteBusinessMessage(Box::new(update))
}

/// A connection as Telegram tells of it. Its data center is the client's own (0 in Bot API mode), so the requests
/// made through it come back to the bridge.
fn business_connection(c: bot::BusinessConnection, peers: &mut Peers) -> base::Update {
    peers.user(&c.user);
    let mut connection = types::BotBusinessConnection::new(c.id, c.user.id, 0, int(c.date));
    connection.disabled = !c.is_enabled;
    connection.rights = c.rights.map(|r| {
        let on = |right: Option<bool>| right.unwrap_or(false);
        base::BusinessBotRights::BusinessBotRights(Box::new(types::BusinessBotRights {
            reply: on(r.can_reply),
            read_messages: on(r.can_read_messages),
            delete_sent_messages: on(r.can_delete_sent_messages),
            delete_received_messages: on(r.can_delete_all_messages),
            edit_name: on(r.can_edit_name),
            edit_bio: on(r.can_edit_bio),
            edit_profile_photo: on(r.can_edit_profile_photo),
            edit_username: on(r.can_edit_username),
            view_gifts: on(r.can_view_gifts_and_stars),
            sell_gifts: on(r.can_convert_gifts_to_stars),
            change_gift_settings: on(r.can_change_gift_settings),
            transfer_and_upgrade_gifts: on(r.can_transfer_and_upgrade_gifts),
            transfer_stars: on(r.can_transfer_stars),
            manage_stories: on(r.can_manage_stories),
        }))
    });
    let connection = base::BotBusinessConnection::BotBusinessConnection(Box::new(connection));
    base::Update::UpdateBotBusinessConnect(Box::new(types::UpdateBotBusinessConnect { connection, qts: 0 }))
}

/// A message of a connected business account's chat, with the connection it came through and the message it replies
/// to. `None` without a connection, which the Bot API always names.
fn business_message(mut m: bot::Message, peers: &mut Peers, edit: bool) -> Option<base::Update> {
    let connection_id = m.business_connection_id.take()?;
    let (raw, reply_to_message) = with_reply(m, peers);
    Some(if edit {
        let update = types::UpdateBotEditBusinessMessage { connection_id, message: raw, reply_to_message, qts: 0 };
        base::Update::UpdateBotEditBusinessMessage(Box::new(update))
    } else {
        let update = types::UpdateBotNewBusinessMessage { connection_id, message: raw, reply_to_message, qts: 0 };
        base::Update::UpdateBotNewBusinessMessage(Box::new(update))
    })
}

/// A message and the one it replies to, as the updates of a business account's chats carry them.
fn with_reply(m: bot::Message, peers: &mut Peers) -> (base::Message, Option<base::Message>) {
    let reply = m.reply_to_message.clone().map(|reply| base::Message::Message(Box::new(message(*reply, peers))));
    (base::Message::Message(Box::new(message(m, peers))), reply)
}

/// A press on a business account's message comes with the message and its connection, as over MTProto. `None` when
/// the query id isn't a number, as the Bot API always sends it, or the message is of a kind this layer doesn't know.
pub(crate) fn callback_query(q: bot::CallbackQuery, peers: &mut Peers) -> Option<base::Update> {
    let query_id = q.id.parse().ok()?;
    let chat_instance = q.chat_instance.parse().unwrap_or(0);
    peers.user(&q.from);
    let data = q.data.map(String::into_bytes);
    if let Some(id) = q.inline_message_id {
        // An id this layer can't decode is zeroed rather than dropping the press: answering it still works, and
        // the edit helpers refuse it.
        let msg_id = id.parse::<InlineMessageId>().map_or_else(
            |_| {
                let placeholder = types::InputBotInlineMessageID { dc_id: 0, id: 0, access_hash: 0 };
                base::InputBotInlineMessageID::InputBotInlineMessageID(Box::new(placeholder))
            },
            |id| id.0,
        );
        let mut update = types::UpdateInlineBotCallbackQuery::new(query_id, q.from.id, msg_id, chat_instance);
        (update.data, update.game_short_name) = (data, q.game_short_name);
        return Some(base::Update::UpdateInlineBotCallbackQuery(Box::new(update)));
    }
    let (chat, message_id) = match q.message? {
        bot::MaybeInaccessibleMessage::Message(mut m) => {
            if let Some(connection_id) = m.business_connection_id.take() {
                let (message, reply_to_message) = with_reply(*m, peers);
                let update = types::UpdateBusinessBotCallbackQuery {
                    query_id,
                    user_id: q.from.id,
                    connection_id,
                    message,
                    reply_to_message,
                    chat_instance,
                    data,
                };
                return Some(base::Update::UpdateBusinessBotCallbackQuery(Box::new(update)));
            }
            peers.chat(&m.chat);
            (m.chat.id, m.message_id)
        }
        bot::MaybeInaccessibleMessage::InaccessibleMessage(m) => {
            peers.chat(&m.chat);
            (m.chat.id, m.message_id)
        }
        bot::MaybeInaccessibleMessage::Unknown(_) => return None,
    };
    let mut update =
        types::UpdateBotCallbackQuery::new(query_id, q.from.id, get_peer(chat), int(message_id), chat_instance);
    (update.data, update.game_short_name) = (data, q.game_short_name);
    Some(base::Update::UpdateBotCallbackQuery(Box::new(update)))
}

/// `None` when the query id isn't a number, as the Bot API always sends it.
pub(crate) fn inline_query(q: bot::InlineQuery, peers: &mut Peers) -> Option<base::Update> {
    let query_id = q.id.parse().ok()?;
    peers.user(&q.from);
    let mut update = types::UpdateBotInlineQuery::new(query_id, q.from.id, q.query, q.offset);
    let geo = |l: bot::Location| types::GeoPoint::new(l.longitude, l.latitude, 0);
    update.geo = q.location.map(|l| base::GeoPoint::GeoPoint(Box::new(geo(l))));
    update.peer_type = q.chat_type.as_deref().and_then(|kind| {
        use base::InlineQueryPeerType as P;
        Some(match kind {
            "sender" => P::InlineQueryPeerTypeSameBotPM,
            "private" => P::InlineQueryPeerTypePM,
            "group" => P::InlineQueryPeerTypeChat,
            "supergroup" => P::InlineQueryPeerTypeMegagroup,
            "channel" => P::InlineQueryPeerTypeBroadcast,
            _ => return None,
        })
    });
    Some(base::Update::UpdateBotInlineQuery(Box::new(update)))
}

fn reply_header(m: &bot::Message, peers: &mut Peers) -> Option<base::MessageReplyHeader> {
    if let Some(story) = &m.reply_to_story {
        peers.chat(&story.chat);
        let header = types::MessageReplyStoryHeader { peer: get_peer(story.chat.id), story_id: int(story.id) };
        return Some(base::MessageReplyHeader::MessageReplyStoryHeader(Box::new(header)));
    }
    let replied = m.reply_to_message.as_ref().map(|r| int(r.message_id));
    // A comment thread or any reply thread of a supergroup has its id too, without being a forum topic.
    let thread = m.message_thread_id.map(int);
    let external = m.external_reply.as_deref();
    if replied.is_none() && thread.is_none() && external.is_none() {
        return None;
    }
    if let Some(from) = m.reply_to_message.as_ref().and_then(|r| r.from.as_ref()) {
        peers.user(from);
    }
    // In a thread, a message that replies to nothing replies to the thread's first message, as in MTProto.
    let reply_to_msg_id = replied.or_else(|| external.and_then(|e| e.message_id).map(int)).or(thread);
    let reply_to_peer_id = external.and_then(|e| e.chat.as_ref()).map(|chat| {
        peers.chat(chat);
        get_peer(chat.id)
    });
    let quote = m.quote.as_ref();
    let header = types::MessageReplyHeader {
        forum_topic: thread.is_some() && m.is_topic_message.unwrap_or(false),
        quote: quote.is_some_and(|q| q.is_manual.unwrap_or(false)),
        reply_to_msg_id,
        reply_to_peer_id,
        reply_from: external.map(|e| fwd_header(&e.origin, peers)),
        reply_to_top_id: thread.filter(|&top| reply_to_msg_id != Some(top)),
        quote_text: quote.map(|q| q.text.clone()),
        quote_entities: quote.and_then(|q| q.entities.as_ref()).map(|list| entities(list, peers)),
        quote_offset: quote.map(|q| int(q.position)),
        todo_item_id: m.reply_to_checklist_task_id.map(int),
        poll_option: m.reply_to_poll_option_id.clone().map(String::into_bytes),
        ..Default::default()
    };
    Some(base::MessageReplyHeader::MessageReplyHeader(Box::new(header)))
}

fn fwd_header(origin: &bot::MessageOrigin, peers: &mut Peers) -> base::MessageFwdHeader {
    let (date, from_id, from_name, channel_post, post_author) = match origin {
        bot::MessageOrigin::User(o) => {
            peers.user(&o.sender_user);
            (o.date, Some(get_peer(o.sender_user.id)), None, None, None)
        }
        bot::MessageOrigin::HiddenUser(o) => (o.date, None, Some(o.sender_user_name.clone()), None, None),
        bot::MessageOrigin::Chat(o) => {
            peers.chat(&o.sender_chat);
            (o.date, Some(get_peer(o.sender_chat.id)), None, None, o.author_signature.clone())
        }
        bot::MessageOrigin::Channel(o) => {
            peers.chat(&o.chat);
            (o.date, Some(get_peer(o.chat.id)), None, Some(int(o.message_id)), o.author_signature.clone())
        }
        bot::MessageOrigin::Unknown => (0, None, None, None, None),
    };
    let mut header = types::MessageFwdHeader::new(int(date));
    (header.from_id, header.from_name, header.channel_post, header.post_author) =
        (from_id, from_name, channel_post, post_author);
    base::MessageFwdHeader::MessageFwdHeader(Box::new(header))
}

/// Entity kinds this layer has no TL for are left out.
pub(crate) fn entities(list: &[bot::MessageEntity], peers: &mut Peers) -> Vec<base::MessageEntity> {
    list.iter().filter_map(|e| entity(e, peers)).collect()
}

fn entity(e: &bot::MessageEntity, peers: &mut Peers) -> Option<base::MessageEntity> {
    use base::MessageEntity as E;
    let (offset, length) = (int(e.offset), int(e.length));
    Some(match e.r#type.as_str() {
        "mention" => E::MessageEntityMention(types::MessageEntityMention { offset, length }),
        "hashtag" => E::MessageEntityHashtag(types::MessageEntityHashtag { offset, length }),
        "cashtag" => E::MessageEntityCashtag(types::MessageEntityCashtag { offset, length }),
        "bot_command" => E::MessageEntityBotCommand(types::MessageEntityBotCommand { offset, length }),
        "url" => E::MessageEntityUrl(types::MessageEntityUrl { offset, length }),
        "email" => E::MessageEntityEmail(types::MessageEntityEmail { offset, length }),
        "phone_number" => E::MessageEntityPhone(types::MessageEntityPhone { offset, length }),
        "bold" => E::MessageEntityBold(types::MessageEntityBold { offset, length }),
        "italic" => E::MessageEntityItalic(types::MessageEntityItalic { offset, length }),
        "underline" => E::MessageEntityUnderline(types::MessageEntityUnderline { offset, length }),
        "strikethrough" => E::MessageEntityStrike(types::MessageEntityStrike { offset, length }),
        "spoiler" => E::MessageEntitySpoiler(types::MessageEntitySpoiler { offset, length }),
        "code" => E::MessageEntityCode(types::MessageEntityCode { offset, length }),
        "pre" => {
            let language = e.language.clone().unwrap_or_default();
            E::MessageEntityPre(Box::new(types::MessageEntityPre { offset, length, language }))
        }
        "text_link" => {
            let url = e.url.clone().unwrap_or_default();
            E::MessageEntityTextUrl(Box::new(types::MessageEntityTextUrl { offset, length, url }))
        }
        "text_mention" => {
            let user = e.user.as_ref()?;
            peers.user(user);
            E::MessageEntityMentionName(Box::new(types::MessageEntityMentionName { offset, length, user_id: user.id }))
        }
        "custom_emoji" => {
            let document_id = e.custom_emoji_id.as_deref()?.parse().ok()?;
            E::MessageEntityCustomEmoji(Box::new(types::MessageEntityCustomEmoji { offset, length, document_id }))
        }
        "blockquote" | "expandable_blockquote" => {
            let collapsed = e.r#type == "expandable_blockquote";
            E::MessageEntityBlockquote(Box::new(types::MessageEntityBlockquote { collapsed, offset, length }))
        }
        "date_time" => {
            let format = e.date_time_format.as_deref().unwrap_or_default();
            let has = |c| format.contains(c);
            E::MessageEntityFormattedDate(Box::new(types::MessageEntityFormattedDate {
                relative: has('r'),
                short_time: has('t'),
                long_time: has('T'),
                short_date: has('d'),
                long_date: has('D'),
                day_of_week: has('w'),
                offset,
                length,
                date: int(e.unix_time?),
            }))
        }
        _ => return None,
    })
}

/// A file a message carries, as its attributes describe it.
struct File<'a> {
    file_id: &'a str,
    mime_type: &'a str,
    size: Option<i64>,
    thumbnail: Option<&'a bot::PhotoSize>,
    attributes: Vec<base::DocumentAttribute>,
    video: bool,
    round: bool,
    voice: bool,
}

/// `None` for media of another kind, and for a file id that doesn't decode.
fn media(m: &bot::Message) -> Option<base::MessageMedia> {
    let (date, spoiler) = (int(m.date), m.has_media_spoiler.unwrap_or(false));
    if let Some(sizes) = &m.photo {
        return photo(sizes, date, spoiler);
    }
    let file = if let Some(a) = &m.animation {
        let video = video_attribute(a.duration, a.width, a.height, false);
        let attributes = named(vec![video, base::DocumentAttribute::DocumentAttributeAnimated], &a.file_name);
        let mime_type = a.mime_type.as_deref().unwrap_or("video/mp4");
        file(&a.file_id, mime_type, a.file_size, a.thumbnail.as_ref(), attributes)
    } else if let Some(v) = &m.video {
        let attributes = named(vec![video_attribute(v.duration, v.width, v.height, false)], &v.file_name);
        let mime_type = v.mime_type.as_deref().unwrap_or("video/mp4");
        File { video: true, ..file(&v.file_id, mime_type, v.file_size, v.thumbnail.as_ref(), attributes) }
    } else if let Some(v) = &m.video_note {
        let attributes = vec![video_attribute(v.duration, v.length, v.length, true)];
        File { round: true, ..file(&v.file_id, "video/mp4", v.file_size, v.thumbnail.as_ref(), attributes) }
    } else if let Some(a) = &m.audio {
        let audio = audio_attribute(false, a.duration, a.title.clone(), a.performer.clone());
        let mime_type = a.mime_type.as_deref().unwrap_or("audio/mpeg");
        file(&a.file_id, mime_type, a.file_size, a.thumbnail.as_ref(), named(vec![audio], &a.file_name))
    } else if let Some(v) = &m.voice {
        let attributes = vec![audio_attribute(true, v.duration, None, None)];
        let mime_type = v.mime_type.as_deref().unwrap_or("audio/ogg");
        File { voice: true, ..file(&v.file_id, mime_type, v.file_size, None, attributes) }
    } else if let Some(s) = &m.sticker {
        let sticker = types::DocumentAttributeSticker {
            mask: s.r#type == "mask",
            alt: s.emoji.clone().unwrap_or_default(),
            stickerset: s.set_name.as_deref().map_or(base::InputStickerSet::InputStickerSetEmpty, input_sticker_set),
            mask_coords: None,
        };
        let size = types::DocumentAttributeImageSize { w: int(s.width), h: int(s.height) };
        let attributes = vec![
            base::DocumentAttribute::DocumentAttributeSticker(Box::new(sticker)),
            base::DocumentAttribute::DocumentAttributeImageSize(size),
        ];
        let mime_type = match (s.is_animated, s.is_video) {
            (true, _) => "application/x-tgsticker",
            (_, true) => "video/webm",
            _ => "image/webp",
        };
        file(&s.file_id, mime_type, s.file_size, s.thumbnail.as_ref(), attributes)
    } else if let Some(d) = &m.document {
        let mime_type = d.mime_type.as_deref().unwrap_or("application/octet-stream");
        file(&d.file_id, mime_type, d.file_size, d.thumbnail.as_ref(), named(Vec::new(), &d.file_name))
    } else {
        return None;
    };
    document(file, date, spoiler)
}

fn file<'a>(
    file_id: &'a str,
    mime_type: &'a str,
    size: Option<i64>,
    thumbnail: Option<&'a bot::PhotoSize>,
    attributes: Vec<base::DocumentAttribute>,
) -> File<'a> {
    File { file_id, mime_type, size, thumbnail, attributes, video: false, round: false, voice: false }
}

fn named(mut attributes: Vec<base::DocumentAttribute>, file_name: &Option<String>) -> Vec<base::DocumentAttribute> {
    if let Some(file_name) = file_name {
        let name = types::DocumentAttributeFilename { file_name: file_name.clone() };
        attributes.push(base::DocumentAttribute::DocumentAttributeFilename(Box::new(name)));
    }
    attributes
}

fn video_attribute(duration: i64, w: i64, h: i64, round_message: bool) -> base::DocumentAttribute {
    base::DocumentAttribute::DocumentAttributeVideo(Box::new(types::DocumentAttributeVideo {
        round_message,
        supports_streaming: false,
        nosound: false,
        duration: duration as f64,
        w: int(w),
        h: int(h),
        preload_prefix_size: None,
        video_start_ts: None,
        video_codec: None,
        display_metadata: None,
    }))
}

fn audio_attribute(
    voice: bool,
    duration: i64,
    title: Option<String>,
    performer: Option<String>,
) -> base::DocumentAttribute {
    let audio = types::DocumentAttributeAudio { voice, duration: int(duration), title, performer, waveform: None };
    base::DocumentAttribute::DocumentAttributeAudio(Box::new(audio))
}

fn document(file: File<'_>, date: i32, spoiler: bool) -> Option<base::MessageMedia> {
    let id = FileId::decode(file.file_id).ok()?;
    let size = file.size.unwrap_or(0);
    let mut document = types::Document::new(
        id.media_id,
        id.access_hash,
        id.file_reference,
        date,
        file.mime_type.into(),
        size,
        id.dc_id,
        file.attributes,
    );
    document.thumbs = file.thumbnail.and_then(photo_size).map(|size| vec![size]);
    let media = types::MessageMediaDocument {
        document: Some(base::Document::Document(Box::new(document))),
        video: file.video,
        round: file.round,
        voice: file.voice,
        spoiler,
        ..Default::default()
    };
    Some(base::MessageMedia::MessageMediaDocument(Box::new(media)))
}

fn photo(sizes: &[bot::PhotoSize], date: i32, spoiler: bool) -> Option<base::MessageMedia> {
    let media = types::MessageMediaPhoto { photo: Some(photo_object(sizes, date)?), spoiler, ..Default::default() };
    Some(base::MessageMedia::MessageMediaPhoto(Box::new(media)))
}

/// The TL photo of these sizes; `None` for none, or for a file id that doesn't decode.
fn photo_object(sizes: &[bot::PhotoSize], date: i32) -> Option<base::Photo> {
    let id = FileId::decode(&sizes.last()?.file_id).ok()?;
    let sizes = sizes.iter().filter_map(photo_size).collect();
    let photo = types::Photo::new(id.media_id, id.access_hash, id.file_reference, date, sizes, id.dc_id);
    Some(base::Photo::Photo(Box::new(photo)))
}

/// One size, named by the letter its file id carries, or by its width when the id has none.
fn photo_size(photo: &bot::PhotoSize) -> Option<base::PhotoSize> {
    let letter = match FileId::decode(&photo.file_id).ok()?.thumbnail_source {
        Some(ThumbnailSource::Thumbnail { size, .. }) => size,
        _ => [(100, 's'), (320, 'm'), (800, 'x'), (1280, 'y')]
            .into_iter()
            .find(|&(max, _)| photo.width <= max)
            .map_or('w', |(_, letter)| letter),
    };
    Some(base::PhotoSize::PhotoSize(Box::new(types::PhotoSize {
        r#type: letter.to_string(),
        w: int(photo.width),
        h: int(photo.height),
        size: photo.file_size.map_or(0, int),
    })))
}

fn inline_markup(markup: bot::InlineKeyboardMarkup) -> base::ReplyMarkup {
    let rows = markup
        .inline_keyboard
        .into_iter()
        .map(|row| {
            let buttons = row.into_iter().map(inline_button).collect();
            base::KeyboardInlineButtonRow::KeyboardInlineButtonRow(Box::new(types::KeyboardInlineButtonRow { buttons }))
        })
        .collect();
    let markup = types::ReplyInlineMarkup { force_reply: markup.force_reply.unwrap_or(false), rows };
    base::ReplyMarkup::ReplyInlineMarkup(Box::new(markup))
}

/// A login button comes as a plain link, as the Bot API itself shows it; a button of a kind added later as a disabled
/// one, so the layout stays.
fn inline_button(b: bot::InlineKeyboardButton) -> base::KeyboardInlineButton {
    use base::InlineButtonType as T;
    let switch = |query: String, same_peer: bool, peer_types: Option<Vec<base::InlineQueryPeerType>>| {
        T::InlineButtonTypeSwitchInline(Box::new(types::InlineButtonTypeSwitchInline { same_peer, query, peer_types }))
    };
    let kind = if let Some(data) = b.callback_data {
        T::InlineButtonTypeCallback(Box::new(types::InlineButtonTypeCallback {
            requires_password: false,
            data: data.into_bytes(),
        }))
    } else if let Some(url) = b.url.or(b.login_url.map(|login| login.url)) {
        T::InlineButtonTypeUrl(Box::new(types::InlineButtonTypeUrl { url }))
    } else if let Some(app) = b.web_app {
        T::InlineButtonTypeWebView(Box::new(types::InlineButtonTypeWebView { url: app.url }))
    } else if let Some(query) = b.switch_inline_query {
        switch(query, false, None)
    } else if let Some(query) = b.switch_inline_query_current_chat {
        switch(query, true, None)
    } else if let Some(chosen) = b.switch_inline_query_chosen_chat {
        use base::InlineQueryPeerType as P;
        let allowed = [
            (chosen.allow_user_chats, P::InlineQueryPeerTypePM),
            (chosen.allow_bot_chats, P::InlineQueryPeerTypeBotPM),
            (chosen.allow_group_chats, P::InlineQueryPeerTypeChat),
            (chosen.allow_group_chats, P::InlineQueryPeerTypeMegagroup),
            (chosen.allow_channel_chats, P::InlineQueryPeerTypeBroadcast),
        ];
        let peer_types = allowed.into_iter().filter(|(on, _)| *on == Some(true)).map(|(_, kind)| kind).collect();
        switch(chosen.query.unwrap_or_default(), false, Some(peer_types))
    } else if let Some(copy) = b.copy_text {
        T::InlineButtonTypeCopy(Box::new(types::InlineButtonTypeCopy { copy_text: copy.text }))
    } else if b.callback_game.is_some() {
        T::InlineButtonTypeGame
    } else if b.pay == Some(true) {
        T::InlineButtonTypeBuy
    } else {
        T::InlineButtonTypeDisabled
    };
    let style = match b.style.as_deref() {
        Some("primary") => ButtonStyle::Primary,
        Some("danger") => ButtonStyle::Danger,
        Some("success") => ButtonStyle::Success,
        _ => ButtonStyle::Default,
    };
    let icon = b.icon_custom_emoji_id.as_deref().and_then(|id| id.parse().ok());
    let button = types::KeyboardInlineButton { style: style.write_with_icon(icon), text: b.text, r#type: kind };
    base::KeyboardInlineButton::KeyboardInlineButton(Box::new(button))
}

/// The user an input user names; `me` stands for `inputUserSelf`.
pub(crate) fn input_user_id(user: &base::InputUser, me: i64) -> Option<i64> {
    match user {
        base::InputUser::InputUser(u) => Some(u.user_id),
        base::InputUser::InputUserFromMessage(u) => Some(u.user_id),
        base::InputUser::InputUserSelf => Some(me),
        base::InputUser::InputUserEmpty => None,
    }
}

/// The Bot API entities of TL ones; kinds the Bot API has no name for (bank cards, TON addresses, diffs) are left
/// out.
pub(crate) fn entities_json(list: &[base::MessageEntity], me: i64) -> Value {
    Value::Array(list.iter().filter_map(|e| entity_json(e, me)).collect())
}

fn entity_json(e: &base::MessageEntity, me: i64) -> Option<Value> {
    use base::MessageEntity as E;
    let mut out = Map::new();
    let (kind, offset, length) = match e {
        E::MessageEntityMention(e) => ("mention", e.offset, e.length),
        E::MessageEntityHashtag(e) => ("hashtag", e.offset, e.length),
        E::MessageEntityCashtag(e) => ("cashtag", e.offset, e.length),
        E::MessageEntityBotCommand(e) => ("bot_command", e.offset, e.length),
        E::MessageEntityUrl(e) => ("url", e.offset, e.length),
        E::MessageEntityEmail(e) => ("email", e.offset, e.length),
        E::MessageEntityPhone(e) => ("phone_number", e.offset, e.length),
        E::MessageEntityBold(e) => ("bold", e.offset, e.length),
        E::MessageEntityItalic(e) => ("italic", e.offset, e.length),
        E::MessageEntityUnderline(e) => ("underline", e.offset, e.length),
        E::MessageEntityStrike(e) => ("strikethrough", e.offset, e.length),
        E::MessageEntitySpoiler(e) => ("spoiler", e.offset, e.length),
        E::MessageEntityCode(e) => ("code", e.offset, e.length),
        E::MessageEntityPre(e) => {
            if !e.language.is_empty() {
                out.insert("language".into(), e.language.clone().into());
            }
            ("pre", e.offset, e.length)
        }
        E::MessageEntityTextUrl(e) => {
            out.insert("url".into(), e.url.clone().into());
            ("text_link", e.offset, e.length)
        }
        E::MessageEntityMentionName(e) => {
            out.insert("user".into(), mentioned(e.user_id));
            ("text_mention", e.offset, e.length)
        }
        E::InputMessageEntityMentionName(e) => {
            out.insert("user".into(), mentioned(input_user_id(&e.user_id, me)?));
            ("text_mention", e.offset, e.length)
        }
        E::MessageEntityCustomEmoji(e) => {
            out.insert("custom_emoji_id".into(), e.document_id.to_string().into());
            ("custom_emoji", e.offset, e.length)
        }
        E::MessageEntityBlockquote(e) if e.collapsed => ("expandable_blockquote", e.offset, e.length),
        E::MessageEntityBlockquote(e) => ("blockquote", e.offset, e.length),
        E::MessageEntityFormattedDate(e) => {
            out.insert("unix_time".into(), e.date.into());
            let format: String = if e.relative {
                "r".into()
            } else {
                [
                    (e.day_of_week, 'w'),
                    (e.long_date, 'D'),
                    (e.short_date && !e.long_date, 'd'),
                    (e.long_time, 'T'),
                    (e.short_time && !e.long_time, 't'),
                ]
                .into_iter()
                .filter_map(|(set, letter)| set.then_some(letter))
                .collect()
            };
            if !format.is_empty() {
                out.insert("date_time_format".into(), format.into());
            }
            ("date_time", e.offset, e.length)
        }
        _ => return None,
    };
    out.insert("type".into(), kind.into());
    out.insert("offset".into(), offset.into());
    out.insert("length".into(), length.into());
    Some(Value::Object(out))
}

/// A text mention names its user by id; the Bot API reads nothing else of it.
fn mentioned(user_id: i64) -> Value {
    json!({ "id": user_id, "is_bot": false, "first_name": "" })
}

/// The Bot API keyboard of a TL one. Buttons that ask for users or chats, and callback buttons behind the cloud
/// password, have no Bot API form.
pub(crate) fn markup_json(markup: &base::ReplyMarkup, me: i64) -> Result<Value> {
    let mut out = Map::new();
    match markup {
        base::ReplyMarkup::ReplyInlineMarkup(m) => {
            let mut rows = Vec::with_capacity(m.rows.len());
            for base::KeyboardInlineButtonRow::KeyboardInlineButtonRow(row) in &m.rows {
                let buttons = row.buttons.iter().map(|b| inline_button_json(b, me)).collect::<Result<Vec<_>>>()?;
                rows.push(Value::Array(buttons));
            }
            out.insert("inline_keyboard".into(), Value::Array(rows));
            if m.force_reply {
                out.insert("force_reply".into(), true.into());
            }
        }
        base::ReplyMarkup::ReplyKeyboardMarkup(m) => {
            let mut rows = Vec::with_capacity(m.rows.len());
            for base::KeyboardButtonRow::KeyboardButtonRow(row) in &m.rows {
                let buttons = row.buttons.iter().map(keyboard_button_json).collect::<Result<Vec<_>>>()?;
                rows.push(Value::Array(buttons));
            }
            out.insert("keyboard".into(), Value::Array(rows));
            out.insert("resize_keyboard".into(), m.resize.into());
            out.insert("one_time_keyboard".into(), m.single_use.into());
            out.insert("is_persistent".into(), m.persistent.into());
            out.insert("selective".into(), m.selective.into());
            if m.force_reply {
                out.insert("force_reply".into(), true.into());
            }
            if let Some(placeholder) = &m.placeholder {
                out.insert("input_field_placeholder".into(), placeholder.clone().into());
            }
        }
        base::ReplyMarkup::ReplyKeyboardHide(m) => {
            out.insert("remove_keyboard".into(), true.into());
            out.insert("selective".into(), m.selective.into());
        }
        base::ReplyMarkup::ReplyKeyboardForceReply(m) => {
            out.insert("force_reply".into(), true.into());
            out.insert("selective".into(), m.selective.into());
            if let Some(placeholder) = &m.placeholder {
                out.insert("input_field_placeholder".into(), placeholder.clone().into());
            }
        }
    }
    Ok(Value::Object(out))
}

fn style_json(style: Option<&base::KeyboardButtonStyle>, out: &mut Map<String, Value>) {
    if let Some(base::KeyboardButtonStyle::KeyboardButtonStyle(s)) = style {
        let name = match (s.bg_primary, s.bg_danger, s.bg_success) {
            (true, _, _) => Some("primary"),
            (_, true, _) => Some("danger"),
            (_, _, true) => Some("success"),
            _ => None,
        };
        if let Some(name) = name {
            out.insert("style".into(), name.into());
        }
        if let Some(icon) = s.icon {
            out.insert("icon_custom_emoji_id".into(), icon.to_string().into());
        }
    }
}

fn inline_button_json(button: &base::KeyboardInlineButton, me: i64) -> Result<Value> {
    use base::InlineButtonType as T;
    let base::KeyboardInlineButton::KeyboardInlineButton(b) = button;
    let mut out = Map::new();
    out.insert("text".into(), b.text.clone().into());
    style_json(b.style.as_ref(), &mut out);
    let (key, value) = match &b.r#type {
        T::InlineButtonTypeUrl(t) => ("url", t.url.clone().into()),
        T::InlineButtonTypeCallback(t) if t.requires_password => {
            return Err(unsupported("callback buttons behind the cloud password"));
        }
        // The Bot API takes text; replacing bad bytes would change what comes back in the callback query.
        T::InlineButtonTypeCallback(t) => match std::str::from_utf8(&t.data) {
            Ok(data) => ("callback_data", data.into()),
            Err(_) => return Err(Error::InvalidArgument("callback data must be UTF-8 over the Bot API")),
        },
        T::InlineButtonTypeWebView(t) => ("web_app", json!({ "url": t.url })),
        T::InlineButtonTypeUrlAuth(t) => ("login_url", json!({ "url": t.url, "forward_text": t.fwd_text })),
        T::InputInlineButtonTypeUrlAuth(t) => {
            let write = t.request_write_access;
            ("login_url", json!({ "url": t.url, "forward_text": t.fwd_text, "request_write_access": write }))
        }
        T::InlineButtonTypeSwitchInline(t) if t.same_peer => {
            ("switch_inline_query_current_chat", t.query.clone().into())
        }
        T::InlineButtonTypeSwitchInline(t) => match &t.peer_types {
            None => ("switch_inline_query", t.query.clone().into()),
            Some(kinds) => {
                use base::InlineQueryPeerType as P;
                let mut chosen = Map::new();
                chosen.insert("query".into(), t.query.clone().into());
                for kind in kinds {
                    let key = match kind {
                        P::InlineQueryPeerTypePM => "allow_user_chats",
                        P::InlineQueryPeerTypeBotPM => "allow_bot_chats",
                        P::InlineQueryPeerTypeChat | P::InlineQueryPeerTypeMegagroup => "allow_group_chats",
                        P::InlineQueryPeerTypeBroadcast => "allow_channel_chats",
                        _ => continue,
                    };
                    chosen.insert(key.into(), true.into());
                }
                ("switch_inline_query_chosen_chat", Value::Object(chosen))
            }
        },
        T::InputInlineButtonTypeUserProfile(t) => {
            let id = input_user_id(&t.user_id, me).ok_or_else(|| unsupported("profile buttons without a user"))?;
            ("url", format!("tg://user?id={id}").into())
        }
        T::InlineButtonTypeCopy(t) => ("copy_text", json!({ "text": t.copy_text })),
        T::InlineButtonTypeGame => ("callback_game", json!({})),
        T::InlineButtonTypeBuy => ("pay", true.into()),
        T::InlineButtonTypeDisabled => ("disabled", json!({})),
        _ => return Err(unsupported("this kind of inline button")),
    };
    out.insert(key.into(), value);
    Ok(Value::Object(out))
}

fn keyboard_button_json(button: &base::KeyboardButton) -> Result<Value> {
    use base::ButtonType as T;
    let base::KeyboardButton::KeyboardButton(b) = button;
    let mut out = Map::new();
    out.insert("text".into(), b.text.clone().into());
    style_json(b.style.as_ref(), &mut out);
    match &b.r#type {
        T::ButtonTypeDefault => {}
        T::ButtonTypeRequestPhone => {
            out.insert("request_contact".into(), true.into());
        }
        T::ButtonTypeRequestGeoLocation => {
            out.insert("request_location".into(), true.into());
        }
        T::ButtonTypeRequestPoll(p) => {
            let poll = match p.quiz {
                Some(true) => json!({ "type": "quiz" }),
                Some(false) => json!({ "type": "regular" }),
                None => json!({}),
            };
            out.insert("request_poll".into(), poll);
        }
        T::ButtonTypeSimpleWebView(w) => {
            out.insert("web_app".into(), json!({ "url": w.url }));
        }
        T::ButtonTypeRequestPeer(t) => {
            let (key, request) = request_peer_json(t.button_id, &t.peer_type, t.max_quantity, (false, false, false));
            out.insert(key.into(), request);
        }
        T::InputButtonTypeRequestPeer(t) => {
            let shared = (t.name_requested, t.username_requested, t.photo_requested);
            let (key, request) = request_peer_json(t.button_id, &t.peer_type, t.max_quantity, shared);
            out.insert(key.into(), request);
        }
    }
    Ok(Value::Object(out))
}

/// A button that asks the user to pick users, a chat or a new bot, as the Bot API's `request_users`, `request_chat`
/// or `request_managed_bot`; `shared` says whether the names, usernames and photos go along too.
fn request_peer_json(
    button_id: i32,
    peer_type: &base::RequestPeerType,
    max_quantity: i32,
    (name, username, photo): (bool, bool, bool),
) -> (&'static str, Value) {
    use base::RequestPeerType as P;
    let mut request = Map::new();
    request.insert("request_id".into(), button_id.into());
    let mut flag = |key: &str, on: Option<bool>| {
        if let Some(on) = on {
            request.insert(key.into(), on.into());
        }
    };
    let key = match peer_type {
        P::RequestPeerTypeUser(t) => {
            flag("user_is_bot", t.bot);
            flag("user_is_premium", t.premium);
            flag("request_name", name.then_some(true));
            flag("request_username", username.then_some(true));
            flag("request_photo", photo.then_some(true));
            request.insert("max_quantity".into(), max_quantity.into());
            "request_users"
        }
        P::RequestPeerTypeChat(t) => {
            flag("chat_is_channel", Some(false));
            flag("chat_is_forum", t.forum);
            flag("chat_has_username", t.has_username);
            flag("chat_is_created", t.creator.then_some(true));
            flag("bot_is_member", t.bot_participant.then_some(true));
            flag("request_title", name.then_some(true));
            flag("request_username", username.then_some(true));
            flag("request_photo", photo.then_some(true));
            chat_rights(&mut request, t.user_admin_rights.as_ref(), t.bot_admin_rights.as_ref());
            "request_chat"
        }
        P::RequestPeerTypeBroadcast(t) => {
            flag("chat_is_channel", Some(true));
            flag("chat_has_username", t.has_username);
            flag("chat_is_created", t.creator.then_some(true));
            flag("request_title", name.then_some(true));
            flag("request_username", username.then_some(true));
            flag("request_photo", photo.then_some(true));
            chat_rights(&mut request, t.user_admin_rights.as_ref(), t.bot_admin_rights.as_ref());
            "request_chat"
        }
        P::RequestPeerTypeCreateBot(t) => {
            if let Some(name) = &t.suggested_name {
                request.insert("suggested_name".into(), name.clone().into());
            }
            if let Some(username) = &t.suggested_username {
                request.insert("suggested_username".into(), username.clone().into());
            }
            "request_managed_bot"
        }
    };
    (key, Value::Object(request))
}

fn chat_rights(
    out: &mut Map<String, Value>,
    user: Option<&base::ChatAdminRights>,
    bot: Option<&base::ChatAdminRights>,
) {
    if let Some(rights) = user {
        out.insert("user_administrator_rights".into(), admin_rights_json(rights));
    }
    if let Some(rights) = bot {
        out.insert("bot_administrator_rights".into(), admin_rights_json(rights));
    }
}

/// The Bot API's `ChatAdministratorRights` of TL admin rights.
pub(crate) fn admin_rights_json(rights: &base::ChatAdminRights) -> Value {
    let base::ChatAdminRights::ChatAdminRights(r) = rights;
    json!({
        "is_anonymous": r.anonymous,
        "can_manage_chat": r.other,
        "can_delete_messages": r.delete_messages,
        "can_manage_video_chats": r.manage_call,
        "can_restrict_members": r.ban_users,
        "can_promote_members": r.add_admins,
        "can_change_info": r.change_info,
        "can_invite_users": r.invite_users,
        "can_post_stories": r.post_stories,
        "can_edit_stories": r.edit_stories,
        "can_delete_stories": r.delete_stories,
        "can_post_messages": r.post_messages,
        "can_edit_messages": r.edit_messages,
        "can_pin_messages": r.pin_messages,
        "can_manage_topics": r.manage_topics,
        "can_manage_direct_messages": r.manage_direct_messages,
        "can_manage_tags": r.manage_ranks,
        "can_send_welcome_messages": r.manage_welcome_messages,
    })
}

/// The Bot API form of an inline query result sent by link or as text. Results by file (`inputBotInlineResultPhoto`,
/// `...Document`) would need a Bot API file id, which a TL input file doesn't carry.
pub(crate) fn inline_result_json(result: &base::InputBotInlineResult, me: i64) -> Result<Value> {
    use base::InputBotInlineMessage as M;
    let base::InputBotInlineResult::InputBotInlineResult(r) = result else {
        return Err(unsupported("inline results sent by file"));
    };
    let mut out = Map::new();
    out.insert("id".into(), r.id.clone().into());
    let (content, caption, markup) = match &r.send_message {
        M::InputBotInlineMessageText(m) => {
            let mut content = Map::new();
            content.insert("message_text".into(), m.message.clone().into());
            if let Some(list) = &m.entities {
                content.insert("entities".into(), entities_json(list, me));
            }
            if m.no_webpage || m.invert_media {
                let preview = json!({ "is_disabled": m.no_webpage, "show_above_text": m.invert_media });
                content.insert("link_preview_options".into(), preview);
            }
            (Some(Value::Object(content)), None, m.reply_markup.as_ref())
        }
        M::InputBotInlineMessageMediaAuto(m) => {
            (None, Some((&m.message, m.entities.as_deref())), m.reply_markup.as_ref())
        }
        _ => return Err(unsupported("inline results with this kind of message")),
    };
    let url = |document: &Option<base::InputWebDocument>| {
        document.as_ref().map(|document| {
            let base::InputWebDocument::InputWebDocument(d) = document;
            (d.url.clone(), d.mime_type.clone())
        })
    };
    let (content_url, mime_type) = url(&r.content).unzip();
    let thumbnail = url(&r.thumb).map(|(url, _)| url).or_else(|| content_url.clone());
    let kind = match (r.r#type.as_str(), mime_type.as_deref()) {
        ("article", _) => "article",
        ("photo", _) => "photo",
        ("gif", Some("video/mp4")) => "mpeg4_gif",
        ("gif", _) => "gif",
        ("video", _) => "video",
        ("audio", _) => "audio",
        ("voice", _) => "voice",
        ("file", _) | ("document", _) => "document",
        _ => return Err(unsupported("this kind of inline result")),
    };
    out.insert("type".into(), kind.into());
    // An article is its message; a media result is its file, by URL. Without them Telegram refuses the whole answer
    // with a bare 400, so the answer fails here instead, naming what's missing.
    if kind == "article" && content.is_none() {
        return Err(unsupported("article inline results that send anything but text"));
    }
    let content_key = match kind {
        "article" => None,
        "photo" => Some("photo_url"),
        "mpeg4_gif" => Some("mpeg4_url"),
        "gif" => Some("gif_url"),
        "video" => Some("video_url"),
        "audio" => Some("audio_url"),
        "voice" => Some("voice_url"),
        _ => Some("document_url"),
    };
    match (content_key, content_url) {
        (Some(key), Some(url)) => {
            out.insert(key.into(), url.into());
        }
        (Some(_), None) => return Err(unsupported("inline media results without a content URL")),
        (None, _) => {}
    }
    if let (true, Some(mime_type)) = (matches!(kind, "video" | "document"), mime_type) {
        out.insert("mime_type".into(), mime_type.into());
    }
    if let (false, Some(thumbnail)) = (matches!(kind, "audio" | "voice"), thumbnail) {
        out.insert("thumbnail_url".into(), thumbnail.into());
    }
    if let Some(title) = &r.title {
        out.insert("title".into(), title.clone().into());
    }
    if let Some(description) = &r.description {
        out.insert("description".into(), description.clone().into());
    }
    if let (Some(url), "article") = (&r.url, kind) {
        out.insert("url".into(), url.clone().into());
    }
    if let Some(content) = content {
        out.insert("input_message_content".into(), content);
    }
    if let Some((caption, list)) = caption.filter(|(caption, _)| !caption.is_empty()) {
        out.insert("caption".into(), caption.clone().into());
        if let Some(list) = list {
            out.insert("caption_entities".into(), entities_json(list, me));
        }
    }
    if let Some(markup) = markup {
        out.insert("reply_markup".into(), markup_json(markup, me)?);
    }
    Ok(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_json(id: i64) -> Value {
        json!({ "id": id, "is_bot": false, "first_name": "Ann", "username": "ann" })
    }

    fn parse_message(value: Value, me: i64) -> (types::Message, Peers) {
        let parsed: bot::Message = serde_json::from_value(value).unwrap();
        let mut peers = Peers::new(me);
        (message(parsed, &mut peers), peers)
    }

    #[test]
    fn text_message_keeps_sender_entities_reply_and_keyboard() {
        let (raw, peers) = parse_message(
            json!({
                "message_id": 10,
                "date": 1_700_000_000,
                "from": user_json(7),
                "chat": { "id": 7, "type": "private", "first_name": "Ann" },
                "text": "/start now",
                "entities": [{ "type": "bot_command", "offset": 0, "length": 6 }],
                "reply_to_message": {
                    "message_id": 9, "date": 1, "chat": { "id": 7, "type": "private" }, "text": "hi"
                },
                "reply_markup": { "inline_keyboard": [[{ "text": "Go", "callback_data": "go" }]] }
            }),
            99,
        );
        assert_eq!((raw.id, raw.date, raw.message.as_str()), (10, 1_700_000_000, "/start now"));
        assert_eq!(raw.from_id, Some(get_peer(7)));
        assert_eq!(raw.peer_id, get_peer(7));
        assert!(!raw.out);
        let command = types::MessageEntityBotCommand { offset: 0, length: 6 };
        let entity = base::MessageEntity::MessageEntityBotCommand(command);
        assert_eq!(raw.entities, Some(vec![entity]));
        let Some(base::MessageReplyHeader::MessageReplyHeader(reply)) = &raw.reply_to else { panic!("no reply") };
        assert_eq!(reply.reply_to_msg_id, Some(9));
        let Some(base::ReplyMarkup::ReplyInlineMarkup(markup)) = &raw.reply_markup else { panic!("no keyboard") };
        let base::KeyboardInlineButtonRow::KeyboardInlineButtonRow(row) = &markup.rows[0];
        let base::KeyboardInlineButton::KeyboardInlineButton(button) = &row.buttons[0];
        let base::InlineButtonType::InlineButtonTypeCallback(data) = &button.r#type else { panic!("not a callback") };
        assert_eq!(data.data, b"go");
        // The sender and the private chat are one user, min and without an access hash.
        assert_eq!(peers.users.len(), 1);
        let base::User::User(user) = &peers.users[0] else { panic!("empty user") };
        assert!(user.min && user.access_hash.is_none());
        assert_eq!(user.username.as_deref(), Some("ann"));
    }

    #[test]
    fn channel_post_is_a_min_channel_with_no_sender() {
        let (raw, peers) = parse_message(
            json!({
                "message_id": 3,
                "date": 5,
                "chat": { "id": -1_001_234_567_890_i64, "type": "channel", "title": "News", "username": "news" },
                "sender_chat": { "id": -1_001_234_567_890_i64, "type": "channel", "title": "News" },
                "text": "hello"
            }),
            99,
        );
        assert!(raw.post);
        assert_eq!(raw.from_id, None);
        assert_eq!(raw.peer_id, base::Peer::PeerChannel(types::PeerChannel { channel_id: 1_234_567_890 }));
        let [base::Chat::Channel(channel)] = &peers.chats[..] else { panic!("expected one channel") };
        assert!(channel.min && channel.broadcast && !channel.megagroup && channel.access_hash.is_none());
        assert_eq!(channel.title, "News");
        assert!(matches!(message_update(raw, false), base::Update::UpdateNewChannelMessage(_)));
    }

    #[test]
    fn photo_and_document_decode_their_file_ids() {
        let photo_id = FileId {
            thumbnail_source: Some(ThumbnailSource::Thumbnail { file_type: crate::enums::FileType::Photo, size: 'y' }),
            ..FileId::new(crate::enums::FileType::Photo, 2, 555, 666, &[1, 2])
        }
        .encode();
        let document_id = FileId::new(crate::enums::FileType::Document, 4, 777, 888, &[3]).encode();
        let (raw, _) = parse_message(
            json!({
                "message_id": 1, "date": 5, "chat": { "id": -42, "type": "group", "title": "G" },
                "from": user_json(7),
                "photo": [{
                    "file_id": photo_id, "file_unique_id": "u", "width": 1280, "height": 720, "file_size": 99
                }],
                "caption": "look"
            }),
            99,
        );
        assert_eq!(raw.message, "look");
        let Some(base::MessageMedia::MessageMediaPhoto(media)) = &raw.media else { panic!("no photo") };
        let Some(base::Photo::Photo(photo)) = &media.photo else { panic!("empty photo") };
        assert_eq!((photo.id, photo.access_hash, photo.dc_id), (555, 666, 2));
        assert_eq!(photo.file_reference, vec![1, 2]);
        let Some(base::PhotoSize::PhotoSize(size)) = photo.sizes.first() else { panic!("no size") };
        assert_eq!((size.r#type.as_str(), size.w, size.h, size.size), ("y", 1280, 720, 99));

        let (raw, _) = parse_message(
            json!({
                "message_id": 2, "date": 5, "chat": { "id": -42, "type": "group", "title": "G" },
                "voice": { "file_id": document_id, "file_unique_id": "u", "duration": 3, "file_size": 10 }
            }),
            99,
        );
        let Some(base::MessageMedia::MessageMediaDocument(media)) = &raw.media else { panic!("no document") };
        assert!(media.voice);
        let Some(base::Document::Document(document)) = &media.document else { panic!("empty document") };
        assert_eq!((document.id, document.access_hash, document.dc_id, document.size), (777, 888, 4, 10));
        assert_eq!(document.mime_type, "audio/ogg");
    }

    #[test]
    fn callback_query_names_the_pressed_message() {
        let query: bot::CallbackQuery = serde_json::from_value(json!({
            "id": "-4242",
            "from": user_json(7),
            "message": {
                "message_id": 15, "date": 9, "chat": { "id": 7, "type": "private", "first_name": "Ann" }, "text": "pick"
            },
            "chat_instance": "123456789",
            "data": "go"
        }))
        .unwrap();
        let mut peers = Peers::new(99);
        let Some(base::Update::UpdateBotCallbackQuery(update)) = callback_query(query, &mut peers) else {
            panic!("not a callback query")
        };
        assert_eq!((update.query_id, update.user_id, update.msg_id), (-4242, 7, 15));
        assert_eq!((update.peer.clone(), update.chat_instance), (get_peer(7), 123_456_789));
        assert_eq!(update.data.as_deref(), Some(&b"go"[..]));
    }

    #[test]
    fn a_press_on_a_business_message_names_its_connection() {
        let chat = json!({ "id": 7, "type": "private", "first_name": "Ann" });
        let query: bot::CallbackQuery = serde_json::from_value(json!({
            "id": "1",
            "from": user_json(7),
            "message": {
                "message_id": 15, "date": 9, "chat": chat, "text": "pick", "business_connection_id": "conn",
                "reply_to_message": { "message_id": 14, "date": 8, "chat": chat, "text": "menu?" }
            },
            "chat_instance": "3",
            "data": "go"
        }))
        .unwrap();
        let mut peers = Peers::new(99);
        let Some(base::Update::UpdateBusinessBotCallbackQuery(update)) = callback_query(query, &mut peers) else {
            panic!("not a business callback query")
        };
        assert_eq!((update.query_id, update.user_id, update.chat_instance), (1, 7, 3));
        assert_eq!((update.connection_id.as_str(), update.data.as_deref()), ("conn", Some(&b"go"[..])));
        let base::Message::Message(message) = &update.message else { panic!("no message") };
        assert_eq!((message.id, message.message.as_str(), &message.peer_id), (15, "pick", &get_peer(7)));
        let Some(base::Message::Message(reply)) = &update.reply_to_message else { panic!("no replied message") };
        assert_eq!((reply.id, reply.message.as_str()), (14, "menu?"));
    }

    #[test]
    fn entities_go_back_out_as_bot_api_ones() {
        let text_url = types::MessageEntityTextUrl { offset: 1, length: 2, url: "https://e.x".into() };
        let mention =
            types::InputMessageEntityMentionName { offset: 3, length: 4, user_id: base::InputUser::InputUserSelf };
        let list = vec![
            base::MessageEntity::MessageEntityTextUrl(Box::new(text_url)),
            base::MessageEntity::InputMessageEntityMentionName(Box::new(mention)),
            base::MessageEntity::MessageEntityBankCard(types::MessageEntityBankCard { offset: 0, length: 1 }),
        ];
        assert_eq!(
            entities_json(&list, 99),
            json!([
                { "type": "text_link", "offset": 1, "length": 2, "url": "https://e.x" },
                {
                    "type": "text_mention", "offset": 3, "length": 4,
                    "user": { "id": 99, "is_bot": false, "first_name": "" }
                }
            ])
        );
    }

    fn inline_result(kind: &str, content: Option<&str>, send_message: base::InputBotInlineMessage) -> Result<Value> {
        let content = content.map(|url| {
            let document = types::InputWebDocument {
                url: url.into(),
                size: 0,
                mime_type: "image/jpeg".into(),
                attributes: Vec::new(),
            };
            base::InputWebDocument::InputWebDocument(Box::new(document))
        });
        let result = types::InputBotInlineResult {
            id: "r".into(),
            r#type: kind.into(),
            title: Some("T".into()),
            description: None,
            url: None,
            thumb: None,
            content,
            send_message,
        };
        inline_result_json(&base::InputBotInlineResult::InputBotInlineResult(Box::new(result)), 99)
    }

    fn media_auto(caption: &str) -> base::InputBotInlineMessage {
        let m = types::InputBotInlineMessageMediaAuto {
            invert_media: false,
            message: caption.into(),
            entities: None,
            reply_markup: None,
        };
        base::InputBotInlineMessage::InputBotInlineMessageMediaAuto(Box::new(m))
    }

    fn refusal(result: Result<Value>) -> &'static str {
        let error = result.expect_err("an invalid result went out");
        error.downcast_ref::<super::super::bridge::Unsupported>().expect("not an Unsupported").what()
    }

    #[test]
    fn inline_results_missing_what_the_bot_api_requires_fail_by_name() {
        const URL: &str = "https://e.x/a.jpg";
        const NO_URL: &str = "inline media results without a content URL";
        // A photo by URL with its caption sends the photo itself.
        let photo = inline_result("photo", Some(URL), media_auto("look")).unwrap();
        let fields = (&photo["type"], &photo["photo_url"], &photo["caption"], &photo["thumbnail_url"]);
        assert_eq!(fields, (&json!("photo"), &json!(URL), &json!("look"), &json!(URL)));
        assert!(photo.get("input_message_content").is_none());
        // An article has no file to send, so it needs a text message.
        let article = refusal(inline_result("article", None, media_auto("x")));
        assert_eq!(article, "article inline results that send anything but text");
        // A media result names its file by URL.
        assert_eq!(refusal(inline_result("photo", None, media_auto("x"))), NO_URL);
        assert_eq!(refusal(inline_result("video", None, media_auto(""))), NO_URL);
    }

    #[test]
    fn callback_data_goes_out_as_is_or_not_at_all() {
        let button = |data: &[u8]| {
            let callback = types::InlineButtonTypeCallback { requires_password: false, data: data.to_vec() };
            let r#type = base::InlineButtonType::InlineButtonTypeCallback(Box::new(callback));
            let button = types::KeyboardInlineButton { style: None, text: "Go".into(), r#type };
            inline_button_json(&base::KeyboardInlineButton::KeyboardInlineButton(Box::new(button)), 99)
        };
        assert_eq!(button("go ✓".as_bytes()).unwrap()["callback_data"], json!("go ✓"));
        // Replacing the bad byte would hand the handler data it never sent.
        assert!(matches!(button(&[0x67, 0xff]), Err(Error::InvalidArgument(_))));
    }

    #[tokio::test]
    async fn polled_messages_carry_places_contacts_dice_polls_checklists_and_games() {
        let client = crate::Client::offline();
        let read = |content: Value| {
            let chat = json!({ "id": 7, "type": "private", "first_name": "Ann" });
            let mut message = json!({ "message_id": 4, "date": 5, "from": user_json(7), "chat": chat });
            message.as_object_mut().unwrap().extend(content.as_object().unwrap().clone());
            let parsed: bot::Update = serde_json::from_value(json!({ "update_id": 1, "message": message })).unwrap();
            let mut peers = Peers::new(99);
            let update = update(parsed, &mut peers).expect("a message update");
            let updates =
                types::Updates { updates: vec![update], users: peers.users, chats: peers.chats, date: 5, seq: 0 };
            let updates = base::Updates::Updates(Box::new(updates));
            crate::types::Message::all_from_updates(&client, updates).next().expect("a message")
        };
        let location = || json!({ "latitude": 1.5, "longitude": 2.5 });

        let m = read(json!({ "location": location() }));
        let place = m.location().expect("a location");
        assert_eq!((place.latitude, place.longitude), (1.5, 2.5));
        // A venue comes with its location set too; the venue wins.
        let venue = json!({ "location": location(), "title": "Cafe", "address": "St" });
        let m = read(json!({ "location": location(), "venue": venue }));
        assert_eq!(m.venue().map(|v| v.title.as_str()), Some("Cafe"));
        let m = read(json!({ "contact": { "phone_number": "+100", "first_name": "Bo" } }));
        assert_eq!(m.contact().map(|c| c.phone_number.as_str()), Some("+100"));
        let m = read(json!({ "dice": { "emoji": "🎲", "value": 6 } }));
        assert_eq!(m.dice().map(|d| (d.emoji.as_str(), d.value)), Some(("🎲", 6)));
        let m = read(json!({ "poll": {
            "id": "55", "question": "Lunch?", "total_voter_count": 0, "is_closed": false, "is_anonymous": true,
            "type": "regular", "allows_multiple_answers": false, "allows_revoting": false, "members_only": false,
            "options": [{ "persistent_id": "a", "text": "Yes", "voter_count": 0 }],
        }}));
        assert_eq!(m.poll().map(|p| p.question.as_str()), Some("Lunch?"));
        let m = read(json!({ "checklist": { "title": "Trip", "tasks": [{ "id": 1, "text": "Bags" }] } }));
        assert_eq!(m.checklist().map(|c| (c.title.as_str(), c.tasks.len())), Some(("Trip", 1)));
        let m = read(json!({ "game": { "title": "Snake", "description": "Eat", "photo": [] } }));
        assert_eq!(m.game().map(|g| g.title.as_str()), Some("Snake"));
    }
}
