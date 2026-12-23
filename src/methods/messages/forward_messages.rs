use super::send_options::{SendOptions, send_builder};
use crate::Client;
use crate::errors::{Error, Result};
use crate::raw::{base, functions};
use crate::types::{Message, PeerRef, SuggestedPostParameters};

#[must_use = "a request does nothing until it is awaited"]
/// Request built by [`Client::forward_messages`]. Awaiting it returns the forwarded [`Message`]s.
pub struct ForwardMessages<'a> {
    client: &'a Client,
    chat_id: PeerRef,
    from_chat_id: PeerRef,
    message_ids: &'a [i32],
    options: SendOptions,
    // Why awaiting fails before anything is sent, when the source can't be forwarded at all.
    refused: Option<&'static str>,
    video_start_timestamp: Option<i32>,
}

impl Client {
    /// Forwards `message_ids` from `from_chat_id` to `chat_id`.
    ///
    /// Takes 1 to 100 ids, otherwise it returns `Error::InvalidArgument`. Returns the forwarded [`Message`]s.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.forward_messages("me", -1001234567890, &[10, 11]).await?;
    /// # Ok(()) }
    /// ```
    pub fn forward_messages<'a>(
        &'a self,
        chat_id: impl Into<PeerRef>,
        from_chat_id: impl Into<PeerRef>,
        message_ids: &'a [i32],
    ) -> ForwardMessages<'a> {
        ForwardMessages {
            client: self,
            chat_id: chat_id.into(),
            from_chat_id: from_chat_id.into(),
            message_ids,
            options: SendOptions::default(),
            refused: None,
            video_start_timestamp: None,
        }
    }
}

impl ForwardMessages<'_> {
    pub(crate) fn refuse(mut self, reason: &'static str) -> Self {
        self.refused = Some(reason);
        self
    }

    /// Starts the forwarded videos playing at this many seconds (the request's `video_timestamp`) instead of at the
    /// start.
    pub fn video_start_timestamp(mut self, seconds: i32) -> Self {
        self.video_start_timestamp = Some(seconds);
        self
    }

    async fn send(self) -> Result<Vec<Message>> {
        if let Some(reason) = self.refused {
            return Err(Error::InvalidArgument(reason));
        }
        if !(1..=100).contains(&self.message_ids.len()) {
            return Err(Error::InvalidArgument("forwards take 1 to 100 message ids"));
        }
        let client = self.client;
        let (chat_id, to_peer) = client.resolve(&self.chat_id).await?;
        let from_peer = client.resolve(&self.from_chat_id).await?.1;
        // Forwards name the topic in top_msg_id, so the reply carries none.
        let reply_to = self.options.input_reply_to(client, chat_id, None).await?;
        let paid = self.options.allow_paid_broadcast;
        let mut request = request(from_peer, to_peer, self.message_ids, reply_to, self.options);
        request.video_timestamp = self.video_start_timestamp;
        let updates = client.invoke_to_chat(chat_id, paid, &request).await?;
        Ok(Message::all_from_updates(client, updates).collect())
    }
}

send_builder!(ForwardMessages, Vec<Message>);

pub(super) fn request(
    from_peer: base::InputPeer,
    to_peer: base::InputPeer,
    ids: &[i32],
    reply_to: Option<base::InputReplyTo>,
    options: SendOptions,
) -> functions::messages::ForwardMessages {
    functions::messages::ForwardMessages {
        silent: options.disable_notification,
        background: false,
        with_my_score: false,
        drop_author: false,
        drop_media_captions: false,
        noforwards: options.protect_content,
        allow_paid_floodskip: options.allow_paid_broadcast,
        from_ephemeral: false,
        from_peer,
        id: ids.to_vec(),
        // One random_id per message, so Telegram can drop duplicates when the request is resent.
        random_id: (0..ids.len()).map(|i| options.random_id(i)).collect(),
        to_peer,
        top_msg_id: options.thread(),
        reply_to,
        schedule_date: options.schedule_date,
        schedule_repeat_period: options.schedule_repeat_period,
        send_as: None,
        quick_reply_shortcut: None,
        effect: options.message_effect_id,
        video_timestamp: None,
        allow_paid_stars: options.paid_message_star_count,
        suggested_post: options.suggested_post_parameters.map(SuggestedPostParameters::write),
    }
}

#[cfg(test)]
mod tests {
    use super::super::copy_media_group::tests::album;
    use super::*;
    use crate::raw::Serializable;

    #[test]
    fn one_random_id_per_message() {
        let ids = [3, 1, 2];
        let peers = (base::InputPeer::InputPeerSelf, base::InputPeer::InputPeerEmpty);
        let request = request(peers.0, peers.1, &ids, None, SendOptions::default());
        assert_eq!(request.id, ids);
        assert_eq!(request.random_id.len(), ids.len());
        assert!(request.random_id.iter().enumerate().all(|(i, r)| !request.random_id[..i].contains(r)));
    }

    #[tokio::test]
    async fn forwards_and_copies_take_ids_counted_from_the_chosen_one() {
        let chat = |chat_id| base::InputPeer::InputPeerChat(crate::raw::types::InputPeerChat { chat_id });
        // 42, then 42 + 0x9E3779B97F4A7C15.
        let random_ids = || vec![42, 0x9E37_79B9_7F4A_7C3F_u64 as i64];
        let expected =
            |ids: &[i32]| functions::messages::ForwardMessages::new(chat(6), ids.to_vec(), random_ids(), chat(5));
        let (client, mut rx) = Client::scripted_raw(vec![Ok(album())]);

        // The album is read first, which takes the only answer there is.
        let _ = client.forward_media_group(-5, -6, 8).random_id(42).await;
        rx.try_recv().expect("the album wasn't read");
        assert_eq!(rx.try_recv().expect("no request sent"), expected(&[8, 9]).to_bytes());

        let _ = client.forward_messages(-5, -6, &[3, 1]).random_id(42).await;
        assert_eq!(rx.try_recv().expect("no request sent"), expected(&[3, 1]).to_bytes());

        let _ = client.copy_messages(-5, -6, &[3, 1]).random_id(42).await;
        let copies = functions::messages::ForwardMessages { drop_author: true, ..expected(&[3, 1]) };
        assert_eq!(rx.try_recv().expect("no request sent"), copies.to_bytes());
    }

    #[test]
    fn options_map_to_forward_flags() {
        let options = SendOptions {
            disable_notification: true,
            protect_content: true,
            allow_paid_broadcast: true,
            schedule_date: Some(1_900_000_000),
            schedule_repeat_period: Some(86_400),
            message_effect_id: Some(5),
            paid_message_star_count: Some(10),
            message_thread_id: Some(7),
            ..Default::default()
        };
        let r = request(base::InputPeer::InputPeerSelf, base::InputPeer::InputPeerEmpty, &[1], None, options);
        assert_eq!((r.silent, r.noforwards, r.allow_paid_floodskip, r.top_msg_id), (true, true, true, Some(7)));
        assert_eq!((r.schedule_date, r.effect, r.allow_paid_stars), (Some(1_900_000_000), Some(5), Some(10)));
        assert_eq!(r.schedule_repeat_period, Some(86_400));
    }

    #[test]
    fn forwards_to_general_name_no_topic() {
        let options = SendOptions { message_thread_id: Some(1), ..Default::default() };
        let r = request(base::InputPeer::InputPeerSelf, base::InputPeer::InputPeerEmpty, &[1], None, options);
        assert_eq!(r.top_msg_id, None);
    }

    #[tokio::test]
    async fn the_video_start_timestamp_goes_on_the_wire() {
        let (client, mut rx) = Client::recording_raw();
        let _ = client.forward_messages(-5, -6, &[3]).video_start_timestamp(15).await;
        let body = rx.try_recv().expect("no request sent");
        let chat = |chat_id| base::InputPeer::InputPeerChat(crate::raw::types::InputPeerChat { chat_id });
        // The constructor, flags, from_peer, the id vector and the random_id vector header come first.
        let at = 8 + chat(6).to_bytes().len() + 12 + 8;
        let mut expected = request(chat(6), chat(5), &[3], None, SendOptions::default());
        expected.video_timestamp = Some(15);
        expected.random_id = vec![i64::from_le_bytes(body[at..at + 8].try_into().unwrap())];
        assert_eq!(body, expected.to_bytes());
    }
}
