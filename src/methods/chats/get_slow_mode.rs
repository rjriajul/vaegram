use crate::Client;
use crate::errors::Result;
use crate::raw::base;
use crate::types::{PeerRef, SlowMode};
use crate::utils::CHANNEL_OFFSET;

impl Client {
    /// Returns the slow mode the account is under in a supergroup: the delay between its messages, and when it may
    /// send the next one.
    ///
    /// `None` where it isn't held back: the chat has no slow mode, the account is an admin there, or it gave the
    /// group enough boosts to be exempt.
    ///
    /// Each call sends one `channels.getFullChannel`, the request [`get_chat`](Client::get_chat) sends, plus one to
    /// look up a username the client doesn't know yet. Private chats and basic groups have no slow mode and need no
    /// request. Keep the answer rather than asking before every message.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// if let Some(slow) = client.get_slow_mode("@some_group").await? {
    ///     println!("one message every {} s, the next from {:?}", slow.delay, slow.next_send_date);
    /// }
    /// # Ok(()) }
    /// ```
    pub async fn get_slow_mode(&self, chat_id: impl Into<PeerRef>) -> Result<Option<SlowMode>> {
        let chat_id = self.peer_id(chat_id.into()).await?;
        if chat_id > -CHANNEL_OFFSET {
            return Ok(None);
        }
        let (full, entities) = self.full_chat(self.resolve_chat(&chat_id.into()).await?).await?;
        let base::ChatFull::ChannelFull(full) = full else { return Ok(None) };
        let is_admin = matches!(
            entities.chats.get(&chat_id),
            Some(base::Chat::Channel(c)) if c.creator || c.admin_rights.is_some()
        );
        // 0 boosts means the group exempts nobody for boosting.
        let is_exempt = full.boosts_unrestrict.is_some_and(|n| n > 0 && full.boosts_applied.unwrap_or(0) >= n);
        let delay = full.slowmode_seconds.filter(|&delay| delay > 0 && !is_admin && !is_exempt);
        Ok(delay.map(|delay| SlowMode { delay, next_send_date: full.slowmode_next_send_date }))
    }
}

#[cfg(test)]
mod tests {
    use crate::Client;
    use crate::raw::functions::channels;
    use crate::raw::{Serializable, base, types};
    use crate::types::SlowMode;
    use crate::utils::get_channel_id;

    fn channel() -> types::Channel {
        let photo = base::ChatPhoto::ChatPhotoEmpty;
        types::Channel { access_hash: Some(1), megagroup: true, ..types::Channel::new(9, "g".into(), photo, 0) }
    }

    fn full(slowmode_seconds: Option<i32>) -> types::ChannelFull {
        let photo = base::Photo::PhotoEmpty(types::PhotoEmpty { id: 0 });
        let notify = base::PeerNotifySettings::PeerNotifySettings(Box::default());
        let full = types::ChannelFull::new(9, String::new(), 0, 0, 0, photo, notify, Vec::new(), 0);
        types::ChannelFull { slowmode_seconds, slowmode_next_send_date: Some(1_700_000_000), ..full }
    }

    /// What `get_slow_mode` makes of this answer, after its one request.
    async fn read(channel: types::Channel, full: types::ChannelFull) -> Option<SlowMode> {
        let reply = types::messages::ChatFull {
            full_chat: base::ChatFull::ChannelFull(Box::new(full)),
            chats: vec![base::Chat::Channel(Box::new(channel))],
            users: Vec::new(),
        };
        let reply = base::messages::ChatFull::ChatFull(Box::new(reply)).to_bytes();
        let (client, mut sent) = Client::scripted_raw(vec![Ok(reply)]);
        let peer = types::InputPeerChannel { channel_id: 9, access_hash: 1 };
        client.0.peers.lock().unwrap().insert(get_channel_id(9), base::InputPeer::InputPeerChannel(Box::new(peer)));
        let slow = client.get_slow_mode(get_channel_id(9)).await.unwrap();

        let input = types::InputChannel { channel_id: 9, access_hash: 1 };
        let request = channels::GetFullChannel { channel: base::InputChannel::InputChannel(Box::new(input)) };
        assert_eq!(sent.try_recv().unwrap(), request.to_bytes());
        assert!(sent.try_recv().is_err(), "one request is enough");
        slow
    }

    #[tokio::test]
    async fn members_get_the_delay_and_the_next_send_date() {
        let slow = read(channel(), full(Some(30))).await;
        assert_eq!(slow, Some(SlowMode { delay: 30, next_send_date: Some(1_700_000_000) }));
        assert_eq!(read(channel(), full(None)).await, None);
    }

    #[tokio::test]
    async fn admins_and_boosters_are_not_held_back() {
        let rights = base::ChatAdminRights::ChatAdminRights(Box::default());
        assert_eq!(read(types::Channel { admin_rights: Some(rights), ..channel() }, full(Some(30))).await, None);
        assert_eq!(read(types::Channel { creator: true, ..channel() }, full(Some(30))).await, None);

        let boosted = |applied| types::ChannelFull {
            boosts_applied: Some(applied),
            boosts_unrestrict: Some(2),
            ..full(Some(30))
        };
        assert_eq!(read(channel(), boosted(2)).await, None);
        assert!(read(channel(), boosted(1)).await.is_some());
    }

    #[tokio::test]
    async fn private_chats_and_basic_groups_need_no_request() {
        let (client, mut sent) = Client::recording_raw();
        assert_eq!(client.get_slow_mode(7).await.unwrap(), None);
        assert_eq!(client.get_slow_mode(-5).await.unwrap(), None);
        assert!(sent.try_recv().is_err());
    }
}
