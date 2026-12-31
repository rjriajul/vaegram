use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::Client;
use crate::dispatcher::Entities;
use crate::errors::{Error, Result};
use crate::raw::{base, functions, types};
use crate::storage::{USERNAME_TTL, input_peer};
use crate::types::PeerRef;
use crate::utils::{CHANNEL_OFFSET, channel_id_of, chats_of, input_user};

/// Users asked about in one request. Telegram's page on users.getUsers names no limit.
const USERS_AT_ONCE: usize = 100;

pub(crate) enum ChatPeer {
    Group(i64),
    Channel(base::InputChannel),
}

impl Client {
    /// Returns the TL peer for a chat id, username or invite link, with its access hash, for the raw requests sent
    /// with [`invoke`](Client::invoke).
    ///
    /// Together with `invoke` this is the raw escape hatch: the friendly API never needs it.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.resolve_peer("me").await?;
    /// # Ok(()) }
    /// ```
    pub async fn resolve_peer(&self, chat_id: impl Into<PeerRef>) -> Result<base::InputPeer> {
        Ok(self.resolve(&chat_id.into()).await?.1)
    }

    pub(crate) async fn resolve(&self, chat: &PeerRef) -> Result<(i64, base::InputPeer)> {
        let chat_id = match chat {
            PeerRef::Id(id) => *id,
            PeerRef::Me => return Ok((self.0.me.lock().unwrap().id, base::InputPeer::InputPeerSelf)),
            PeerRef::Username(name) => self.username_id(name).await?,
            PeerRef::Invite(hash) => {
                let request = functions::messages::CheckChatInvite { hash: String::from(&**hash) };
                let chat = match self.invoke(&request).await? {
                    base::ChatInvite::ChatInviteAlready(c) => c.chat,
                    base::ChatInvite::ChatInvitePeek(c) => c.chat,
                    base::ChatInvite::ChatInvite(_) => return Err(Error::ChatNotJoined),
                };
                let entities = Entities::new(self, Vec::new(), vec![chat]);
                entities.chats.into_keys().next().ok_or(Error::Unexpected("messages.checkChatInvite sent no chat"))?
            }
        };
        Ok((chat_id, self.resolve_id(chat_id).await?))
    }

    /// A username's peer: from memory or the store while the name is fresh, else from Telegram.
    async fn username_id(&self, name: &str) -> Result<i64> {
        let name = name.trim_start_matches('@').to_ascii_lowercase();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        let fresh = |updated: i64| now.saturating_sub(updated) <= USERNAME_TTL.as_secs() as i64;
        let cached = self.0.peers.lock().unwrap().by_username(&name);
        if let Some((id, _)) = cached.filter(|&(_, updated)| fresh(updated)) {
            return Ok(id);
        }
        match self.0.store.get_peer_by_username(name.clone()).await {
            Ok(Some(record)) => {
                if fresh(record.updated) && input_peer(record.id, record.access_hash).is_some() {
                    let id = record.id;
                    self.0.peers.lock().unwrap().load([record]);
                    return Ok(id);
                }
            }
            Ok(None) => {}
            Err(e) => self
                .0
                .events
                .storage_failed(e.kind(), format_args!("couldn't look @{name} up in storage, asking Telegram: {e}")),
        }
        self.resolve_username(&name).await
    }

    async fn resolve_id(&self, chat_id: i64) -> Result<base::InputPeer> {
        // Bot API ids have at most 52 significant bits; -1000000000000 is channel 0; 0 names nobody except the
        // account itself before login, when its own id is still 0. Checked before the known peers, so a cached
        // entry under such an id can't be handed out.
        let me = self.0.me.lock().unwrap().id;
        if chat_id.unsigned_abs() >= 1 << 52 || chat_id == -CHANNEL_OFFSET || (chat_id == 0 && me != 0) {
            return Err(Error::InvalidArgument("chat_id isn't a valid id"));
        }
        if let Some(peer) = self.known_peer(chat_id).await {
            return Ok(peer);
        }

        let peer = if chat_id > 0 {
            let input = types::InputUser { user_id: chat_id, access_hash: 0 };
            let users = self
                .invoke(&functions::users::GetUsers { id: vec![base::InputUser::InputUser(Box::new(input))] })
                .await?;
            let access_hash = users
                .iter()
                .find_map(|u| match u {
                    base::User::User(u) if u.id == chat_id => u.access_hash,
                    _ => None,
                })
                .ok_or(Error::PeerNotFound(chat_id))?;
            // With its names: the engine may hold them where it can't be asked, as a hybrid's remote side.
            Entities::new(self, users, Vec::new());
            base::InputPeer::InputPeerUser(Box::new(types::InputPeerUser { user_id: chat_id, access_hash }))
        } else if chat_id <= -CHANNEL_OFFSET {
            let channel_id = channel_id_of(chat_id);
            let input = types::InputChannel { channel_id, access_hash: 0 };
            let chats = self
                .invoke(&functions::channels::GetChannels {
                    id: vec![base::InputChannel::InputChannel(Box::new(input))],
                })
                .await?;
            let chats = chats_of(chats);
            let access_hash = chats
                .iter()
                .find_map(|c| match c {
                    base::Chat::Channel(c) if c.id == channel_id => c.access_hash,
                    base::Chat::ChannelForbidden(c) if c.id == channel_id => Some(c.access_hash),
                    base::Chat::Community(c) if c.id == channel_id => c.access_hash,
                    base::Chat::CommunityForbidden(c) if c.id == channel_id => c.access_hash,
                    _ => None,
                })
                .ok_or(Error::PeerNotFound(chat_id))?;
            Entities::new(self, Vec::new(), chats);
            base::InputPeer::InputPeerChannel(Box::new(types::InputPeerChannel { channel_id, access_hash }))
        } else {
            base::InputPeer::InputPeerChat(types::InputPeerChat { chat_id: chat_id.wrapping_neg() })
        };

        self.0.peers.lock().unwrap().insert(chat_id, peer.clone());
        Ok(peer)
    }

    /// The peer of a user or channel this account can address without a request: from memory, or saved in the
    /// store by an earlier run (one hop to the store thread). A failing engine is reported and counts as unknown.
    /// A peer only known from a message it was seen in is checked against the store first: a hash saved in an
    /// earlier run doesn't depend on that message.
    pub(crate) async fn known_peer(&self, chat_id: i64) -> Option<base::InputPeer> {
        let seen_in_message = match self.0.peers.lock().unwrap().get(&chat_id) {
            Some(
                peer @ (base::InputPeer::InputPeerUserFromMessage(_) | base::InputPeer::InputPeerChannelFromMessage(_)),
            ) => Some(peer),
            Some(peer) => return Some(peer),
            None => None,
        };
        if chat_id == self.0.me.lock().unwrap().id {
            return Some(base::InputPeer::InputPeerSelf);
        }
        // Basic groups need no hash.
        if chat_id > 0 || chat_id <= -CHANNEL_OFFSET {
            match self.0.store.get_peer(chat_id).await {
                Ok(Some(record)) => {
                    if let Some(peer) = input_peer(record.id, record.access_hash) {
                        self.0.peers.lock().unwrap().load([record]);
                        return Some(peer);
                    }
                }
                Ok(None) => {}
                Err(e) => self.0.events.storage_failed(
                    e.kind(),
                    format_args!("couldn't look chat {chat_id} up in storage, asking Telegram: {e}"),
                ),
            }
        }
        seen_in_message
    }

    pub(crate) async fn peer_id(&self, chat: PeerRef) -> Result<i64> {
        match chat {
            PeerRef::Id(id) => Ok(id),
            PeerRef::Me => Ok(self.0.me.lock().unwrap().id),
            chat => Ok(self.resolve(&chat).await?.0),
        }
    }

    /// Asks Telegram together about the users among `ids` this account can't address yet, so resolving them one by
    /// one afterwards finds them known. One Telegram doesn't give is left to that, with its own answer or error, and
    /// so is a lone one. Any error but a 400, such as a flood wait, is returned at once, ahead of what an earlier
    /// item would have failed with. Channels aren't asked about: one bad id fails such a request for all of them.
    pub(crate) async fn meet_users(&self, mut ids: Vec<i64>) -> Result<()> {
        ids.retain(|&id| id > 0 && id < 1 << 52);
        ids.sort_unstable();
        ids.dedup();
        if ids.len() < 2 {
            return Ok(());
        }
        let mut unknown = Vec::new();
        for id in ids {
            if self.known_peer(id).await.is_none() {
                unknown.push(id);
            }
        }
        if unknown.len() < 2 {
            return Ok(());
        }
        for ids in unknown.chunks(USERS_AT_ONCE) {
            let input = |&user_id| base::InputUser::InputUser(Box::new(types::InputUser { user_id, access_hash: 0 }));
            let request = functions::users::GetUsers { id: ids.iter().map(input).collect() };
            match self.invoke(&request).await {
                Ok(users) => {
                    Entities::new(self, users, Vec::new());
                }
                Err(e) if e.rpc().is_some_and(|e| e.code == 400) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Unknown users are looked up together; each unknown username or channel costs a request of its own.
    pub(crate) async fn resolve_peers(
        &self,
        chats: impl IntoIterator<Item = impl Into<PeerRef>>,
    ) -> Result<Vec<base::InputPeer>> {
        let chats: Vec<PeerRef> = chats.into_iter().map(Into::into).collect();
        self.meet_users(ids_in(&chats)).await?;
        let mut peers = Vec::with_capacity(chats.len());
        for chat in &chats {
            peers.push(self.resolve(chat).await?.1);
        }
        Ok(peers)
    }

    pub(crate) async fn resolve_users(
        &self,
        users: impl IntoIterator<Item = impl Into<PeerRef>>,
    ) -> Result<Vec<base::InputUser>> {
        let users: Vec<PeerRef> = users.into_iter().map(Into::into).collect();
        self.meet_users(ids_in(&users)).await?;
        let mut input = Vec::with_capacity(users.len());
        for user in &users {
            input.push(self.resolve_user(user).await?);
        }
        Ok(input)
    }

    pub(crate) async fn resolve_user(&self, user: &PeerRef) -> Result<base::InputUser> {
        let (id, peer) = self.resolve(user).await?;
        input_user(peer).ok_or(Error::PeerNotFound(id))
    }

    /// Gives each mention the input user Telegram wants in place of its bare user id. A mention of a user this
    /// account has never met is dropped and its text kept, rather than the whole message failing (a helper bot
    /// captioning a file with the requester's `tg://user` link). Each user is looked up once per call.
    pub(crate) async fn resolve_mentions(
        &self,
        entities: Vec<base::MessageEntity>,
    ) -> Result<Vec<base::MessageEntity>> {
        let ids: Vec<i64> = entities.iter().filter_map(mentioned).map(|(_, _, id)| id).collect();
        if ids.is_empty() {
            return Ok(entities);
        }
        self.meet_users(ids).await?;
        let mut known: HashMap<i64, Option<base::InputUser>> = HashMap::new();
        let mut resolved = Vec::with_capacity(entities.len());
        for entity in entities {
            let Some((offset, length, id)) = mentioned(&entity) else {
                resolved.push(entity);
                continue;
            };
            let user_id = match known.get(&id) {
                Some(user) => user.clone(),
                None => {
                    let user = self.resolve_mentioned(id).await?;
                    known.insert(id, user.clone());
                    user
                }
            };
            if let Some(user_id) = user_id {
                let mention = types::InputMessageEntityMentionName { offset, length, user_id };
                resolved.push(base::MessageEntity::InputMessageEntityMentionName(Box::new(mention)));
            }
        }
        Ok(resolved)
    }

    /// The input user for a mention of `user_id`, or `None` when this account has never met the user: a mention is
    /// dropped and its text kept rather than failing the whole message.
    pub(crate) async fn resolve_mentioned(&self, user_id: i64) -> Result<Option<base::InputUser>> {
        match self.resolve_user(&user_id.into()).await {
            Ok(user) => Ok(Some(user)),
            Err(Error::PeerNotFound(_)) => Ok(None),
            Err(e) if e.is("USER_ID_INVALID") || e.is("PEER_ID_INVALID") => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub(crate) async fn resolve_chat(&self, chat: &PeerRef) -> Result<ChatPeer> {
        match self.resolve(chat).await?.1 {
            base::InputPeer::InputPeerChat(p) => Ok(ChatPeer::Group(p.chat_id)),
            base::InputPeer::InputPeerChannel(p) => {
                let channel = types::InputChannel { channel_id: p.channel_id, access_hash: p.access_hash };
                Ok(ChatPeer::Channel(base::InputChannel::InputChannel(Box::new(channel))))
            }
            // A channel only seen as a min sender: reached through the message it was seen in.
            base::InputPeer::InputPeerChannelFromMessage(p) => {
                let channel =
                    types::InputChannelFromMessage { peer: p.peer, msg_id: p.msg_id, channel_id: p.channel_id };
                Ok(ChatPeer::Channel(base::InputChannel::InputChannelFromMessage(Box::new(channel))))
            }
            _ => Err(Error::InvalidArgument("chat_id is a user, not a group or channel")),
        }
    }

    pub(crate) async fn resolve_channel(&self, chat: &PeerRef) -> Result<base::InputChannel> {
        match self.resolve_chat(chat).await? {
            ChatPeer::Channel(channel) => Ok(channel),
            ChatPeer::Group(_) => Err(Error::InvalidArgument("only supergroups and channels have that")),
        }
    }

    pub(crate) async fn full_chat(&self, chat: ChatPeer) -> Result<(base::ChatFull, Entities)> {
        let base::messages::ChatFull::ChatFull(full) = match chat {
            ChatPeer::Group(chat_id) => self.invoke(&functions::messages::GetFullChat { chat_id }).await?,
            ChatPeer::Channel(channel) => self.invoke(&functions::channels::GetFullChannel { channel }).await?,
        };
        let types::messages::ChatFull { full_chat, chats, users } = *full;
        Ok((full_chat, Entities::new(self, users, chats)))
    }
}

fn ids_in(chats: &[PeerRef]) -> Vec<i64> {
    let id = |chat: &PeerRef| if let PeerRef::Id(id) = chat { Some(*id) } else { None };
    chats.iter().filter_map(id).collect()
}

/// The offset, length and user id of a mention by id.
fn mentioned(entity: &base::MessageEntity) -> Option<(i32, i32, i64)> {
    match entity {
        base::MessageEntity::MessageEntityMentionName(m) => Some((m.offset, m.length, m.user_id)),
        base::MessageEntity::InputMessageEntityMentionName(m) => match &m.user_id {
            base::InputUser::InputUser(u) => Some((m.offset, m.length, u.user_id)),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use crate::Client;
    use crate::errors::{Error, RpcError};
    use crate::raw::functions::{contacts, messages, users};
    use crate::raw::{Identifiable, Serializable, base, types};
    use crate::types::PeerRef;
    use crate::utils::get_channel_id;

    #[tokio::test]
    async fn ids_that_name_no_peer_are_refused() {
        let (client, _rx) = Client::recording_raw();
        // A logged-in account; before login the own id is 0, which resolves to the account itself.
        client.0.me.lock().unwrap().id = 1;
        for id in [0, -super::CHANNEL_OFFSET, i64::MIN, i64::MAX, 1 << 52, -(1 << 52)] {
            let result = client.resolve_peer(id).await;
            assert!(matches!(result, Err(Error::InvalidArgument(_))), "{id}: {result:?}");
        }
        // A cached entry under an impossible id isn't handed out.
        let channel_zero =
            base::InputPeer::InputPeerChannel(Box::new(types::InputPeerChannel { channel_id: 0, access_hash: 1 }));
        client.0.peers.lock().unwrap().insert(-super::CHANNEL_OFFSET, channel_zero);
        assert!(matches!(client.resolve_peer(-super::CHANNEL_OFFSET).await, Err(Error::InvalidArgument(_))));
        // A link with an id that doesn't fit is refused the same way.
        for link in ["t.me/c/-5/1", "t.me/c/0/1", "t.me/c/9223372036854775807/1"] {
            let result = client.resolve_peer(link).await;
            assert!(matches!(result, Err(Error::InvalidArgument(_))), "{link}: {result:?}");
        }
    }

    #[tokio::test]
    async fn resolves_every_kind_of_name() {
        let (client, mut rx) = Client::recording_raw();
        client.0.me.lock().unwrap().id = 1;
        let channel = types::InputPeerChannel { channel_id: 9, access_hash: 1 };
        let channel = base::InputPeer::InputPeerChannel(Box::new(channel));
        client.0.peers.lock().unwrap().insert(get_channel_id(9), channel.clone());
        let group = base::InputPeer::InputPeerChat(types::InputPeerChat { chat_id: 5 });

        let offline = [
            (PeerRef::from("me"), (1, base::InputPeer::InputPeerSelf)),
            (PeerRef::from(1), (1, base::InputPeer::InputPeerSelf)),
            (PeerRef::from(-5), (-5, group)),
            (PeerRef::from("https://t.me/c/9/20"), (get_channel_id(9), channel.clone())),
            (PeerRef::from("-1000000000009"), (get_channel_id(9), channel)),
        ];
        for (chat, expected) in offline {
            assert_eq!(client.resolve(&chat).await.unwrap(), expected, "{chat:?}");
        }
        assert!(rx.try_recv().is_err());

        let online = [
            ("@durov", contacts::ResolveUsername::CONSTRUCTOR_ID),
            ("t.me/durov/5", contacts::ResolveUsername::CONSTRUCTOR_ID),
            ("t.me/+AbC", messages::CheckChatInvite::CONSTRUCTOR_ID),
            ("t.me/joinchat/AbC", messages::CheckChatInvite::CONSTRUCTOR_ID),
        ];
        for (chat, constructor) in online {
            assert!(client.resolve_peer(chat).await.is_err());
            let body = rx.try_recv().expect("no request sent");
            assert_eq!(u32::from_le_bytes(body[..4].try_into().unwrap()), constructor, "{chat}");
        }
    }

    #[tokio::test]
    async fn an_unjoined_invite_link_is_its_own_error() {
        let invite = base::ChatInvite::ChatInvite(Box::new(types::ChatInvite {
            channel: true,
            broadcast: false,
            public: false,
            megagroup: true,
            request_needed: false,
            verified: false,
            scam: false,
            fake: false,
            can_refulfill_subscription: false,
            title: "Private".into(),
            about: None,
            photo: base::Photo::PhotoEmpty(types::PhotoEmpty { id: 0 }),
            participants_count: 3,
            participants: None,
            color: 0,
            subscription_pricing: None,
            subscription_form_id: None,
            bot_verification: None,
        }));
        let (client, _sent) = Client::scripted_raw(vec![Ok(invite.to_bytes())]);
        let result = client.resolve_peer("t.me/+AbC").await;
        assert!(matches!(result, Err(Error::ChatNotJoined)), "{result:?}");
    }

    #[tokio::test]
    async fn a_failing_store_falls_back_to_asking_telegram() {
        let (mut client, mut sent) = Client::scripted_raw(vec![Err(Error::Unexpected("offline"))]);
        let engine = std::sync::Arc::new(crate::storage::Recording::failing());
        std::sync::Arc::get_mut(&mut client.0).unwrap().set_store(engine.clone());
        let result = client.resolve_peer(777).await;
        let body = sent.try_recv().expect("no request sent");
        assert_eq!(u32::from_le_bytes(body[..4].try_into().unwrap()), users::GetUsers::CONSTRUCTOR_ID);
        assert!(matches!(result, Err(Error::Unexpected("offline"))), "{result:?}");
        assert_eq!(engine.calls(), ["get_peer_by_id"]);
    }

    #[tokio::test]
    async fn a_failing_store_sends_names_and_numbers_to_telegram() {
        let offline = || Err(Error::Unexpected("offline"));
        let (mut client, mut sent) = Client::scripted_raw(vec![offline(), offline()]);
        let engine = std::sync::Arc::new(crate::storage::Recording::failing());
        std::sync::Arc::get_mut(&mut client.0).unwrap().set_store(engine.clone());
        let events = client.0.events.record();
        let by_name = client.resolve_peer("@alice").await;
        let by_phone = client.resolve_phone("+1 555 0100").await;
        assert!(matches!(by_name, Err(Error::Unexpected("offline"))), "{by_name:?}");
        assert!(matches!(by_phone, Err(Error::Unexpected("offline"))), "{by_phone:?}");
        let constructor = |body: Vec<u8>| u32::from_le_bytes(body[..4].try_into().unwrap());
        assert_eq!(constructor(sent.try_recv().unwrap()), contacts::ResolveUsername::CONSTRUCTOR_ID);
        assert_eq!(constructor(sent.try_recv().unwrap()), contacts::ResolvePhone::CONSTRUCTOR_ID);
        assert_eq!(engine.calls(), ["get_peer_by_username", "get_peer_by_phone_number"]);
        let reported: Vec<String> = events
            .try_iter()
            .map(|e| match e {
                crate::enums::ClientEvent::StorageFailed { error } => error.to_string(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            reported,
            [
                "couldn't look @alice up in storage, asking Telegram: store is down",
                "couldn't look a phone number up in storage, asking Telegram: store is down",
            ]
        );
    }

    fn user_named(id: i64, username: &str) -> base::User {
        let mut buf = Vec::new();
        // flags: access_hash (bit 0) and username (bit 3)
        0b1001u32.serialize(&mut buf);
        0u32.serialize(&mut buf);
        id.serialize(&mut buf);
        7i64.serialize(&mut buf);
        username.to_owned().serialize(&mut buf);
        base::User::User(Box::new(types::User::deserialize_bare(&mut &buf[..]).unwrap()))
    }

    /// `users.getUsers` for these ids, none with a hash.
    fn asked(ids: &[i64]) -> Vec<u8> {
        let input = |&user_id| base::InputUser::InputUser(Box::new(types::InputUser { user_id, access_hash: 0 }));
        users::GetUsers { id: ids.iter().map(input).collect() }.to_bytes()
    }

    #[tokio::test]
    async fn unknown_mentions_are_looked_up_together_and_keep_their_order() {
        let found = vec![user_named(1, "one"), user_named(3, "three")];
        let nobody: Vec<base::User> = Vec::new();
        let (client, mut sent) = Client::scripted_raw(vec![Ok(found.to_bytes()), Ok(nobody.to_bytes())]);
        let mention = |(offset, user_id)| {
            let mention = types::MessageEntityMentionName { offset, length: 1, user_id };
            base::MessageEntity::MessageEntityMentionName(Box::new(mention))
        };
        let entities = [(0, 3), (1, 2), (2, 1), (3, 3)].map(mention).into();
        let resolved = client.resolve_mentions(entities).await.unwrap();
        let kept: Vec<(i32, i64)> =
            resolved.iter().filter_map(super::mentioned).map(|(offset, _, id)| (offset, id)).collect();
        assert_eq!(kept, [(0, 3), (2, 1), (3, 3)], "only the user nobody knows loses the mention");
        assert_eq!(sent.try_recv().unwrap(), asked(&[1, 2, 3]));
        assert_eq!(sent.try_recv().unwrap(), asked(&[2]), "asked alone, for the answer it always got");
        assert!(sent.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_user_looked_up_by_id_is_known_by_name_too() {
        let found = vec![user_named(1, "one")];
        let (client, mut sent) = Client::scripted_raw(vec![Ok(found.to_bytes())]);
        client.resolve_peer(1).await.unwrap();
        assert_eq!(client.resolve(&PeerRef::Username("one".into())).await.unwrap().0, 1);
        assert_eq!(std::iter::from_fn(|| sent.try_recv().ok()).count(), 1, "the name cost a request");
    }

    #[tokio::test]
    async fn an_id_that_fails_the_shared_lookup_fails_only_itself() {
        let refused = || Err(Error::Rpc(RpcError::parse(400, "USER_ID_INVALID")));
        let found = vec![user_named(1, "one")];
        let (client, mut sent) = Client::scripted_raw(vec![refused(), Ok(found.to_bytes()), refused()]);
        let result = client.resolve_users([1, 2]).await;
        assert!(result.as_ref().is_err_and(|e| e.is("USER_ID_INVALID")), "{result:?}");
        for ids in [&[1, 2][..], &[1], &[2]] {
            assert_eq!(sent.try_recv().unwrap(), asked(ids));
        }
    }

    #[tokio::test]
    async fn a_fresh_username_is_resolved_without_a_request() {
        let (client, mut sent) = Client::scripted_raw(Vec::new());
        crate::dispatcher::Entities::new(&client, vec![user_named(100, "Alice")], Vec::new());
        let (id, _) = client.resolve(&PeerRef::Username("@alice".into())).await.unwrap();
        assert_eq!(id, 100);
        assert!(sent.try_recv().is_err(), "a request went out");
    }

    #[tokio::test]
    async fn a_stale_username_is_looked_up_again() {
        let (client, mut sent) = Client::scripted_raw(vec![Err(Error::Unexpected("offline"))]);
        let mut old = crate::storage::PeerRecord::new(100, 7);
        (old.usernames, old.updated) = (vec!["alice".into()], 1);
        client.0.peers.lock().unwrap().load([old]);
        let _ = client.resolve(&PeerRef::Username("alice".into())).await;
        assert_eq!(
            sent.try_recv().map(|b| u32::from_le_bytes(b[..4].try_into().unwrap())).ok(),
            Some(contacts::ResolveUsername::CONSTRUCTOR_ID)
        );
    }

    #[tokio::test]
    async fn a_stale_name_confirmed_by_telegram_is_fresh_again() {
        let peer = base::Peer::PeerUser(types::PeerUser { user_id: 100 });
        let resolved = types::contacts::ResolvedPeer { peer, chats: Vec::new(), users: vec![user_named(100, "alice")] };
        let reply = base::contacts::ResolvedPeer::ResolvedPeer(Box::new(resolved)).to_bytes();
        let (client, mut sent) = Client::scripted_raw(vec![Ok(reply)]);
        let mut old = crate::storage::PeerRecord::new(100, 7);
        let nine_hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(9 * 60 * 60);
        let then = nine_hours_ago.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        (old.usernames, old.updated) = (vec!["alice".into()], then);
        client.0.peers.lock().unwrap().load([old]);

        for _ in 0..2 {
            let (id, _) = client.resolve(&PeerRef::Username("alice".into())).await.unwrap();
            assert_eq!(id, 100);
        }
        assert!(sent.try_recv().is_ok(), "the stale name was looked up");
        assert!(sent.try_recv().is_err(), "the confirmed name was looked up again");
    }

    #[tokio::test]
    async fn a_min_channel_is_reached_through_its_message() {
        let (client, mut sent) = Client::scripted_raw(vec![Err(Error::Unexpected("offline"))]);
        let group = types::InputPeerChannel { channel_id: 9, access_hash: 1 };
        let group = base::InputPeer::InputPeerChannel(Box::new(group));
        let seen = types::InputPeerChannelFromMessage { peer: group.clone(), msg_id: 42, channel_id: 55 };
        let seen = base::InputPeer::InputPeerChannelFromMessage(Box::new(seen));
        client.0.peers.lock().unwrap().insert(get_channel_id(55), seen);

        let result = client.get_chat(get_channel_id(55)).await;
        assert!(matches!(result, Err(Error::Unexpected("offline"))), "{result:?}");
        let channel = types::InputChannelFromMessage { peer: group, msg_id: 42, channel_id: 55 };
        let channel = base::InputChannel::InputChannelFromMessage(Box::new(channel));
        assert_eq!(sent.try_recv().unwrap(), crate::raw::functions::channels::GetFullChannel { channel }.to_bytes());
    }

    fn community(id: i64, access_hash: i64) -> base::Chat {
        base::Chat::Community(Box::new(types::Community {
            creator: false,
            left: false,
            min: false,
            collapsed_in_dialogs: false,
            id,
            access_hash: Some(access_hash),
            title: "Hub".into(),
            photo: base::ChatPhoto::ChatPhotoEmpty,
            date: 0,
            admin_rights: None,
            default_banned_rights: None,
        }))
    }

    #[tokio::test]
    async fn a_community_keeps_its_access_hash() {
        let chats = types::messages::Chats { chats: vec![community(71, 4)] };
        let (client, mut sent) =
            Client::scripted_raw(vec![Ok(base::messages::Chats::Chats(Box::new(chats)).to_bytes())]);
        crate::dispatcher::Entities::new(&client, Vec::new(), vec![community(70, 3)]);
        let peer = |channel_id, access_hash| {
            base::InputPeer::InputPeerChannel(Box::new(types::InputPeerChannel { channel_id, access_hash }))
        };
        assert_eq!(client.resolve_peer(get_channel_id(70)).await.unwrap(), peer(70, 3));
        assert!(sent.try_recv().is_err(), "a request went out for a community already seen");
        assert_eq!(client.resolve_peer(get_channel_id(71)).await.unwrap(), peer(71, 4));
    }

    #[tokio::test]
    async fn a_stored_hash_wins_over_a_message_context() {
        use crate::storage::{MemoryStorage, PeerRecord, Storage};

        let engine = std::sync::Arc::new(MemoryStorage::new());
        engine.update_peers(&[PeerRecord::new(7, 5)]).await.unwrap();
        let (mut client, mut sent) = Client::scripted_raw(Vec::new());
        std::sync::Arc::get_mut(&mut client.0).unwrap().set_store(engine);
        let group =
            base::InputPeer::InputPeerChannel(Box::new(types::InputPeerChannel { channel_id: 9, access_hash: 1 }));
        let seen = types::InputPeerUserFromMessage { peer: group, msg_id: 42, user_id: 7 };
        client.0.peers.lock().unwrap().insert(7, base::InputPeer::InputPeerUserFromMessage(Box::new(seen)));
        let full = base::InputPeer::InputPeerUser(Box::new(types::InputPeerUser { user_id: 7, access_hash: 5 }));
        assert_eq!(client.resolve_peer(7).await.unwrap(), full);
        assert_eq!(client.0.peers.lock().unwrap().get(&7), Some(full), "the stored hash replaced the context");
        assert!(sent.try_recv().is_err());
    }
}
