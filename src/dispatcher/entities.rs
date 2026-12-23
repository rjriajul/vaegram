use std::ops::Index;

use crate::Client;
use crate::client::Me;
use crate::raw::{base, types};
use crate::storage::PeerCache;
use crate::utils::{channel_id_of, get_channel_id, get_peer_id};

/// Values by Bot-API id, sorted by it. A batch usually names a few peers and each is looked up several times per
/// update, which a binary search over one small block does faster than hashing the id would.
pub(crate) struct ById<T>(Vec<(i64, T)>);

impl<T> ById<T> {
    /// Of two values with one id, the later is kept.
    fn new(mut entries: Vec<(i64, T)>) -> Self {
        entries.sort_by_key(|&(id, _)| id);
        entries.dedup_by(|later, kept| {
            let same = later.0 == kept.0;
            if same {
                std::mem::swap(later, kept);
            }
            same
        });
        ById(entries)
    }

    fn find(&self, id: i64) -> Result<usize, usize> {
        self.0.binary_search_by_key(&id, |&(id, _)| id)
    }

    pub(crate) fn get(&self, id: &i64) -> Option<&T> {
        self.find(*id).ok().map(|at| &self.0[at].1)
    }

    pub(crate) fn contains_key(&self, id: &i64) -> bool {
        self.find(*id).is_ok()
    }

    pub(crate) fn insert(&mut self, id: i64, value: T) {
        match self.find(id) {
            Ok(at) => self.0[at].1 = value,
            Err(at) => self.0.insert(at, (id, value)),
        }
    }

    /// The ids, in ascending order.
    pub(crate) fn keys(&self) -> impl Iterator<Item = &i64> {
        self.0.iter().map(|(id, _)| id)
    }

    pub(crate) fn into_keys(self) -> impl Iterator<Item = i64> {
        self.0.into_iter().map(|(id, _)| id)
    }
}

impl<T> Default for ById<T> {
    fn default() -> Self {
        ById(Vec::new())
    }
}

impl<T> Index<&i64> for ById<T> {
    type Output = T;

    fn index(&self, id: &i64) -> &T {
        self.get(id).expect("no value with this id")
    }
}

impl<T, const N: usize> From<[(i64, T); N]> for ById<T> {
    fn from(entries: [(i64, T); N]) -> Self {
        ById::new(entries.into())
    }
}

#[derive(Default)]
pub(crate) struct Entities {
    pub(crate) users: ById<base::User>,
    pub(crate) chats: ById<base::Chat>,
}

impl Entities {
    /// Only the account itself, from what the client knows of it, for a reply that carries no users.
    pub(crate) fn own(me: &Me) -> Entities {
        let mut entities = Entities::default();
        if me.id == 0 {
            return entities;
        }
        let user = types::User {
            is_self: true,
            contact: false,
            mutual_contact: false,
            deleted: false,
            bot: me.is_bot,
            bot_chat_history: false,
            bot_nochats: false,
            verified: false,
            restricted: false,
            min: false,
            bot_inline_geo: false,
            support: false,
            scam: false,
            apply_min_photo: false,
            fake: false,
            bot_attach_menu: false,
            premium: me.premium.unwrap_or(false),
            attach_menu_enabled: false,
            bot_can_edit: false,
            close_friend: false,
            stories_hidden: false,
            stories_unavailable: false,
            contact_require_premium: false,
            bot_business: false,
            bot_has_main_app: false,
            bot_forum_view: false,
            bot_forum_can_manage_topics: false,
            bot_can_manage_bots: false,
            bot_guestchat: false,
            bot_guard: false,
            bot_forum_sidebar: false,
            id: me.id,
            access_hash: None,
            first_name: None,
            last_name: None,
            username: me.username.as_deref().map(String::from),
            phone: None,
            photo: None,
            status: None,
            bot_info_version: None,
            restriction_reason: None,
            bot_inline_placeholder: None,
            lang_code: None,
            emoji_status: None,
            usernames: None,
            stories_max_id: None,
            color: None,
            profile_color: None,
            bot_active_users: None,
            bot_verification_icon: None,
            send_paid_messages_stars: None,
            linked_community_id: None,
        };
        entities.users.insert(me.id, base::User::User(Box::new(user)));
        entities
    }

    pub(crate) fn new(client: &Client, users: Vec<base::User>, chats: Vec<base::Chat>) -> Entities {
        remember_peers(client, &users, &chats);
        let (mut by_user, mut by_chat) = (Vec::with_capacity(users.len()), Vec::with_capacity(chats.len()));
        for user in users {
            if let base::User::User(u) = &user {
                by_user.push((u.id, user));
            }
        }
        for chat in chats {
            let id = match &chat {
                base::Chat::Chat(c) => match c.id.checked_neg() {
                    Some(id) => id,
                    None => continue,
                },
                base::Chat::ChatForbidden(c) => match c.id.checked_neg() {
                    Some(id) => id,
                    None => continue,
                },
                base::Chat::Channel(c) => get_channel_id(c.id),
                base::Chat::ChannelForbidden(c) => get_channel_id(c.id),
                // Communities are addressed like channels.
                base::Chat::Community(c) => get_channel_id(c.id),
                base::Chat::CommunityForbidden(c) => get_channel_id(c.id),
                _ => continue,
            };
            by_chat.push((id, chat));
        }
        Entities { users: ById::new(by_user), chats: ById::new(by_chat) }
    }

    /// Remembers, for every min user or channel `message` names, the message it was seen in: Telegram sends a min
    /// peer without a hash this account may use, so the message is the only way to address it. Covers the sender,
    /// the forward and external-reply origins, the inline bot, mentions and the users of a join, add or remove.
    /// A peer already known with its own hash keeps it.
    pub(crate) fn remember_min_peers(&self, client: &Client, message: &base::Message) {
        let (msg_id, chat) = match message {
            base::Message::Message(m) => (m.id, &m.peer_id),
            base::Message::MessageService(m) => (m.id, &m.peer_id),
            base::Message::MessageEmpty(_) => return,
        };
        let mut any = false;
        named_peers(message, |id| any |= self.is_min(id));
        if !any {
            return;
        }
        let mut peers = client.0.peers.lock().unwrap();
        let chat = match chat {
            base::Peer::PeerChat(p) => base::InputPeer::InputPeerChat(types::InputPeerChat { chat_id: p.chat_id }),
            chat => match peers.get(&get_peer_id(chat)) {
                Some(peer) => peer.clone(),
                None => return,
            },
        };
        named_peers(message, |id| {
            if !self.is_min(id)
                || matches!(
                    peers.get(&id),
                    Some(base::InputPeer::InputPeerUser(_) | base::InputPeer::InputPeerChannel(_))
                )
            {
                return;
            }
            let peer = chat.clone();
            let input = if id > 0 {
                let user = types::InputPeerUserFromMessage { peer, msg_id, user_id: id };
                base::InputPeer::InputPeerUserFromMessage(Box::new(user))
            } else {
                let channel = types::InputPeerChannelFromMessage { peer, msg_id, channel_id: channel_id_of(id) };
                base::InputPeer::InputPeerChannelFromMessage(Box::new(channel))
            };
            peers.insert(id, input);
        });
    }

    /// Whether Telegram described the user or channel with this Bot-API id as min.
    fn is_min(&self, id: i64) -> bool {
        if id > 0 {
            matches!(self.users.get(&id), Some(base::User::User(u)) if u.min)
        } else {
            matches!(self.chats.get(&id), Some(base::Chat::Channel(c)) if c.min)
        }
    }
}

/// Calls `f` with the Bot-API id of every peer `message` names that may come as a min peer.
fn named_peers(message: &base::Message, mut f: impl FnMut(i64)) {
    fn origin(header: &Option<base::MessageFwdHeader>) -> Option<&base::Peer> {
        match header {
            Some(base::MessageFwdHeader::MessageFwdHeader(h)) => h.from_id.as_ref(),
            None => None,
        }
    }
    fn replied(reply_to: &Option<base::MessageReplyHeader>) -> Option<&base::Peer> {
        match reply_to {
            Some(base::MessageReplyHeader::MessageReplyHeader(h)) => origin(&h.reply_from),
            _ => None,
        }
    }
    match message {
        base::Message::Message(m) => {
            for peer in [m.from_id.as_ref(), origin(&m.fwd_from), replied(&m.reply_to)].into_iter().flatten() {
                f(get_peer_id(peer));
            }
            m.via_bot_id.into_iter().for_each(&mut f);
            for entity in m.entities.iter().flatten() {
                if let base::MessageEntity::MessageEntityMentionName(e) = entity {
                    f(e.user_id);
                }
            }
        }
        base::Message::MessageService(m) => {
            for peer in [m.from_id.as_ref(), replied(&m.reply_to)].into_iter().flatten() {
                f(get_peer_id(peer));
            }
            match &m.action {
                base::MessageAction::MessageActionChatAddUser(a) => a.users.iter().copied().for_each(f),
                base::MessageAction::MessageActionChatDeleteUser(a) => f(a.user_id),
                base::MessageAction::MessageActionChatJoinedByLink(a) => f(a.inviter_id),
                _ => {}
            }
        }
        base::Message::MessageEmpty(_) => {}
    }
}

/// Keeps the access hashes, usernames and phone numbers of `users` and `chats` for later requests.
pub(crate) fn remember_peers(client: &Client, users: &[base::User], chats: &[base::Chat]) {
    let mut peers = client.0.peers.lock().unwrap();
    for user in users {
        let base::User::User(u) = user else { continue };
        // A min user's hash is only good for the message that carried it.
        if let (false, Some(access_hash)) = (u.min, u.access_hash) {
            remember_named(&mut peers, u.id, access_hash, (&u.username, &u.usernames), u.phone.as_deref());
        }
    }
    for chat in chats {
        match chat {
            base::Chat::Channel(c) => {
                if let (false, Some(access_hash)) = (c.min, c.access_hash) {
                    remember_named(&mut peers, get_channel_id(c.id), access_hash, (&c.username, &c.usernames), None);
                }
            }
            base::Chat::ChannelForbidden(c) => peers.remember(get_channel_id(c.id), c.access_hash, &[], None),
            base::Chat::Community(c) => {
                if let (false, Some(access_hash)) = (c.min, c.access_hash) {
                    peers.remember(get_channel_id(c.id), access_hash, &[], None);
                }
            }
            base::Chat::CommunityForbidden(c) => {
                if let Some(access_hash) = c.access_hash {
                    peers.remember(get_channel_id(c.id), access_hash, &[], None);
                }
            }
            _ => {}
        }
    }
}

/// Remembers a peer under the names it can be found by. Most peers have one username, which needs no list.
fn remember_named(
    peers: &mut PeerCache,
    id: i64,
    access_hash: i64,
    names: (&Option<String>, &Option<Vec<base::Username>>),
    phone: Option<&str>,
) {
    match names {
        (Some(username), None) => peers.remember(id, access_hash, &[username], phone),
        (username, usernames) => peers.remember(id, access_hash, &active(username, usernames), phone),
    }
}

/// The names a user or channel can be found by: its username and its active collectible ones, each once.
fn active<'a>(username: &'a Option<String>, usernames: &'a Option<Vec<base::Username>>) -> Vec<&'a str> {
    let mut names: Vec<&str> = username.iter().map(String::as_str).collect();
    for base::Username::Username(u) in usernames.iter().flatten() {
        if u.active && !names.iter().any(|n| n.eq_ignore_ascii_case(&u.username)) {
            names.push(&u.username);
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::{ById, Entities};
    use crate::Client;
    use crate::raw::{Serializable, base, types};
    use crate::types::Message;
    use crate::utils::{get_channel_id, get_peer};

    #[test]
    fn values_are_found_by_id_and_the_later_of_two_wins() {
        let mut by_id = ById::from([(7, "a"), (-5, "b"), (7, "c"), (3, "d"), (7, "e")]);
        assert_eq!(by_id.keys().copied().collect::<Vec<_>>(), [-5, 3, 7]);
        assert_eq!([by_id.get(&7), by_id.get(&3), by_id.get(&4)], [Some(&"e"), Some(&"d"), None]);
        by_id.insert(4, "f");
        by_id.insert(-5, "g");
        assert_eq!((by_id[&4], by_id[&-5], by_id.contains_key(&5)), ("f", "g", false));
        assert_eq!(by_id.into_keys().collect::<Vec<_>>(), [-5, 3, 4, 7]);
    }

    fn name(username: &str, active: bool) -> base::Username {
        let u =
            types::Username { editable: false, active, deletable: false, expired: false, username: username.into() };
        base::Username::Username(u.into())
    }

    fn min_user(id: i64) -> base::User {
        let mut buf = Vec::new();
        (1u32 << 20).serialize(&mut buf);
        0u32.serialize(&mut buf);
        id.serialize(&mut buf);
        base::User::User(Box::new(types::User::deserialize_bare(&mut &buf[..]).unwrap()))
    }

    fn origin(id: i64) -> base::MessageFwdHeader {
        base::MessageFwdHeader::MessageFwdHeader(Box::new(types::MessageFwdHeader {
            imported: false,
            saved_out: false,
            from_id: Some(get_peer(id)),
            from_name: None,
            date: 0,
            channel_post: None,
            post_author: None,
            saved_from_peer: None,
            saved_from_msg_id: None,
            saved_from_id: None,
            saved_from_name: None,
            saved_date: None,
            psa_type: None,
        }))
    }

    fn reply_from(id: i64) -> base::MessageReplyHeader {
        base::MessageReplyHeader::MessageReplyHeader(Box::new(types::MessageReplyHeader {
            reply_to_scheduled: false,
            forum_topic: false,
            quote: false,
            reply_to_ephemeral: false,
            reply_to_msg_id: Some(1),
            reply_to_peer_id: Some(get_peer(get_channel_id(77))),
            reply_from: Some(origin(id)),
            reply_media: None,
            reply_to_top_id: None,
            quote_text: None,
            quote_entities: None,
            quote_offset: None,
            todo_item_id: None,
            poll_option: None,
            quote_rich: None,
        }))
    }

    /// A client that knows the supergroup -1000000000009, and the peer it is reached by.
    fn in_group() -> (Client, base::InputPeer) {
        let client = Client::offline();
        let group =
            base::InputPeer::InputPeerChannel(Box::new(types::InputPeerChannel { channel_id: 9, access_hash: 1 }));
        client.0.peers.lock().unwrap().insert(get_channel_id(9), group.clone());
        (client, group)
    }

    #[test]
    fn a_group_id_that_cannot_be_negated_is_dropped() {
        let client = Client::offline();
        let group = |id: i64| base::Chat::ChatForbidden(types::ChatForbidden { id, title: "g".into() }.into());
        let entities = Entities::new(&client, Vec::new(), vec![group(i64::MIN), group(5)]);
        assert_eq!(entities.chats.keys().copied().collect::<Vec<_>>(), [-5]);
    }

    fn seen_in(group: &base::InputPeer, user_id: i64) -> base::InputPeer {
        let user = types::InputPeerUserFromMessage { peer: group.clone(), msg_id: 42, user_id };
        base::InputPeer::InputPeerUserFromMessage(Box::new(user))
    }

    #[tokio::test]
    async fn min_users_named_anywhere_in_a_message_are_reached_through_it() {
        let (client, group) = in_group();
        let entities = Entities::new(&client, (1..=5).map(min_user).collect(), Vec::new());
        let mut message = Message::bare(42, get_peer(get_channel_id(9)), 0);
        message.from_id = Some(get_peer(1));
        message.fwd_from = Some(origin(2));
        message.reply_to = Some(reply_from(3));
        message.via_bot_id = Some(4);
        message.message = "Eve".into();
        let mention = types::MessageEntityMentionName { offset: 0, length: 3, user_id: 5 };
        message.entities = Some(vec![base::MessageEntity::MessageEntityMentionName(Box::new(mention))]);
        entities.remember_min_peers(&client, &base::Message::Message(Box::new(message)));
        for id in 1..=5 {
            assert_eq!(client.resolve_peer(id).await.unwrap(), seen_in(&group, id), "user {id}");
        }
    }

    #[tokio::test]
    async fn min_users_of_a_service_message_are_reached_through_it() {
        let (client, group) = in_group();
        let entities = Entities::new(&client, (1..=3).map(min_user).collect(), Vec::new());
        let service = |from: i64, action| {
            base::Message::MessageService(Box::new(types::MessageService {
                out: false,
                mentioned: false,
                media_unread: false,
                reactions_are_possible: false,
                silent: false,
                post: false,
                legacy: false,
                id: 42,
                from_id: Some(get_peer(from)),
                peer_id: get_peer(get_channel_id(9)),
                saved_peer_id: None,
                reply_to: None,
                date: 0,
                action,
                reactions: None,
                ttl_period: None,
            }))
        };
        let added = types::MessageActionChatAddUser { users: vec![2] };
        entities
            .remember_min_peers(&client, &service(1, base::MessageAction::MessageActionChatAddUser(Box::new(added))));
        let joined = types::MessageActionChatJoinedByLink { inviter_id: 3 };
        entities.remember_min_peers(&client, &service(3, base::MessageAction::MessageActionChatJoinedByLink(joined)));
        for id in 1..=3 {
            assert_eq!(client.resolve_peer(id).await.unwrap(), seen_in(&group, id), "user {id}");
        }
    }

    #[test]
    fn every_active_username_is_kept_once() {
        let main = Some("Alice".to_owned());
        let others = Some(vec![name("alice", true), name("alice_nft", true), name("old", false)]);
        assert_eq!(super::active(&main, &others), ["Alice", "alice_nft"]);
        assert_eq!(super::active(&None, &others), ["alice", "alice_nft"]);
        assert_eq!(super::active(&main, &None), ["Alice"]);
    }
}
