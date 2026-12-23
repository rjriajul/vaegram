use crate::Client;
use crate::crypto::random;
use crate::enums::ParseMode;
use crate::errors::Result;
use crate::raw::{base, functions, types};
use crate::types::{Message, PeerRef, ReplyMarkup, ReplyParameters, RichMessage, SuggestedPostParameters, Text};

/// What a chosen `random_id` grows by from one message of a call to the next: an odd number, so no two messages share
/// an id, and a large one, so calls numbered 1, 2, 3 don't run into each other's messages. The setter's docs name it,
/// and a repeat after an update relies on it: never change it.
const RANDOM_ID_STEP: i64 = 0x9E37_79B9_7F4A_7C15_u64 as i64;

#[derive(Clone, Default)]
pub(crate) struct SendOptions {
    pub(crate) reply_to: Option<ReplyParameters>,
    pub(crate) message_thread_id: Option<i32>,
    pub(crate) direct_messages_topic_id: Option<PeerRef>,
    pub(crate) reply_markup: Option<ReplyMarkup>,
    pub(crate) business_connection_id: Option<String>,
    pub(crate) disable_notification: bool,
    pub(crate) protect_content: bool,
    pub(crate) allow_paid_broadcast: bool,
    pub(crate) paid_message_star_count: Option<i64>,
    pub(crate) message_effect_id: Option<i64>,
    pub(crate) suggested_post_parameters: Option<SuggestedPostParameters>,
    pub(crate) schedule_date: Option<i32>,
    pub(crate) schedule_repeat_period: Option<i32>,
    pub(crate) random_id: Option<i64>,
    pub(crate) no_webpage: bool,
    pub(crate) invert_media: bool,
}

macro_rules! send_builder {
    ($builder:ident) => {
        send_builder!($builder, $crate::types::Message);

        impl $builder<'_> {
            /// Attaches an inline keyboard or a reply keyboard, or removes or forces a reply.
            /// Without it no keyboard is attached.
            pub fn reply_markup(mut self, markup: impl Into<$crate::types::ReplyMarkup>) -> Self {
                self.options.reply_markup = Some(markup.into());
                self
            }

            /// Sends on behalf of the business account behind this connection id.
            /// Without it the request is made as the account itself.
            pub fn business_connection_id(mut self, id: impl Into<String>) -> Self {
                self.options.business_connection_id = Some(id.into());
                self
            }
        }

        impl $crate::methods::OnBehalf for $builder<'_> {
            fn business_connection(&mut self) -> &mut Option<String> {
                &mut self.options.business_connection_id
            }
        }
    };
    ($builder:ident, $output:ty) => {
        impl $builder<'_> {
            /// Replies to a message, optionally one in another chat or with a quote.
            /// Without it the message is not a reply.
            pub fn reply_to(mut self, reply: impl Into<$crate::types::ReplyParameters>) -> Self {
                self.options.reply_to = Some(reply.into());
                self
            }

            /// Sends into a forum topic; the General topic (id 1) is sent as no topic.
            /// Without it the message goes to the chat itself.
            pub fn message_thread_id(mut self, thread_id: i32) -> Self {
                self.options.message_thread_id = Some(thread_id);
                self
            }

            /// Sends into the direct-messages topic that belongs to this user.
            /// Without it the field is left out of the request.
            pub fn direct_messages_topic_id(mut self, user_id: impl Into<$crate::types::PeerRef>) -> Self {
                self.options.direct_messages_topic_id = Some(user_id.into());
                self
            }

            /// Sends the message silently, so recipients get no notification sound.
            /// Off unless called.
            pub fn disable_notification(mut self) -> Self {
                self.options.disable_notification = true;
                self
            }

            /// Stops recipients from forwarding or saving the message.
            /// Off unless called.
            pub fn protect_content(mut self) -> Self {
                self.options.protect_content = true;
                self
            }

            /// Pays Stars to go over the broadcast limit of 30 messages a second.
            /// Off unless called.
            pub fn allow_paid_broadcast(mut self) -> Self {
                self.options.allow_paid_broadcast = true;
                self
            }

            /// Stars to pay for the message, for chats that charge for incoming messages.
            /// Without it no Stars are paid.
            pub fn paid_message_star_count(mut self, stars: i64) -> Self {
                self.options.paid_message_star_count = Some(stars);
                self
            }

            /// Plays the message effect with this id when the message arrives.
            /// Without it no effect plays.
            pub fn message_effect_id(mut self, effect_id: i64) -> Self {
                self.options.message_effect_id = Some(effect_id);
                self
            }

            /// Sends the message as a suggested post, with the price and time in `parameters`.
            /// Without it the message is not a suggested post.
            pub fn suggested_post_parameters(mut self, parameters: $crate::types::SuggestedPostParameters) -> Self {
                self.options.suggested_post_parameters = Some(parameters);
                self
            }

            /// Schedules the message for this Unix timestamp instead of sending it now.
            /// Without it the message is sent now.
            pub fn schedule_date(mut self, date: i32) -> Self {
                self.options.schedule_date = Some(date);
                self
            }

            /// Repeats a scheduled message every this many seconds; it only has an effect together with
            /// [`schedule_date`](Self::schedule_date), and without it the message is not repeated. Telegram refuses
            /// a period it doesn't offer.
            pub fn schedule_repeat_period(mut self, seconds: i32) -> Self {
                self.options.schedule_repeat_period = Some(seconds);
                self
            }

            /// Sends under this `random_id`, so a send whose answer was lost, such as one that timed out, can be
            /// repeated without posting twice. Without it every call gets a new random id.
            ///
            /// Telegram keeps the ids an account used in a chat for good. A repeat under the same id returns the
            /// message already sent, or fails with `RANDOM_ID_DUPLICATE` while the first send is still running. So
            /// keep the id for repeats of the same send only, and take a new one, other than 0, for anything else.
            ///
            /// In a call that sends several messages (an album, a batch of forwards or copies) the first one takes
            /// `random_id`, and each later one the id before it plus `0x9E3779B97F4A7C15`, wrapping around. Repeat
            /// such a call with the same messages in the same order.
            ///
            /// The Bot API has no such field: a client in Bot API mode fails with `bot_api::Unsupported`.
            pub fn random_id(mut self, random_id: i64) -> Self {
                self.options.random_id = Some(random_id);
                self
            }
        }

        impl $crate::methods::Routable for $builder<'_> {
            fn options(&mut self) -> &mut $crate::methods::messages::SendOptions {
                &mut self.options
            }
        }

        // The options are checked before `send` runs, so a bad one fails before a name is resolved or a file
        // uploaded. Writing the keyboard checks it again, as a backstop for paths that skip this one.
        impl<'a> ::std::future::IntoFuture for $builder<'a> {
            type Output = $crate::Result<$output>;
            type IntoFuture = ::std::pin::Pin<Box<dyn ::std::future::Future<Output = Self::Output> + Send + 'a>>;

            #[cfg(not(feature = "plugins"))]
            fn into_future(self) -> Self::IntoFuture {
                if let Err(e) = self.options.validate(self.client) {
                    return Box::pin(::std::future::ready(Err(e)));
                }
                Box::pin(self.send())
            }

            #[cfg(feature = "plugins")]
            fn into_future(mut self) -> Self::IntoFuture {
                let client = self.client;
                client.before_send(&mut self.options);
                if let Err(e) = self.options.validate(client) {
                    return Box::pin(::std::future::ready(Err(e)));
                }
                // Boxed on its own, as without the feature: a send is large, and is best not held by value again.
                let send = Box::pin(self.send());
                if !client.watches_sends() {
                    return send;
                }
                Box::pin(async move {
                    let sent = send.await?;
                    client.after_send(&sent);
                    Ok(sent)
                })
            }
        }
    };
}
pub(crate) use send_builder;

/// A send builder whose topic, direct-messages topic and business connection can be set from a message.
pub(crate) trait Routable {
    fn options(&mut self) -> &mut SendOptions;
}

macro_rules! caption_setters {
    ($builder:ident $(. $m:ident)?) => {
        impl $builder<'_> {
            /// Parses the text or caption as HTML.
            /// Without it the client's default parse mode applies.
            pub fn html(self) -> Self {
                self.parse_mode($crate::enums::ParseMode::Html)
            }

            /// Parses the text or caption as Markdown.
            /// Without it the client's default parse mode applies.
            pub fn markdown(self) -> Self {
                self.parse_mode($crate::enums::ParseMode::Markdown)
            }

            /// Sets how the text or caption is parsed.
            /// Without it the client's default parse mode applies.
            pub fn parse_mode(mut self, mode: $crate::enums::ParseMode) -> Self {
                self$(.$m)?.parse_mode = Some(mode);
                self
            }
        }
    };
}
pub(crate) use caption_setters;

macro_rules! send_media {
    ($builder:ident) => {
        impl $builder<'_> {
            async fn send(mut self) -> $crate::Result<$crate::types::Message> {
                // Over the Bot API the file goes in the request of `sendPhoto` and the like: nothing is uploaded first.
                #[cfg(feature = "bot-api")]
                if let Some(bot) = self.client.0.bot_api.as_deref() {
                    return bot.send_media(self.client, &self.chat_id, self.media, self.options).await;
                }
                let peer = self.client.resolve(&self.chat_id).await?.1;
                let business = self.options.business_connection_id.as_deref();
                let media = self.client.input_media(&peer, &self.media, self.progress.take(), business).await?;
                self.options.invert_media = self.media.show_caption_above_media;
                let (caption, parse_mode) = (self.media.caption, self.media.parse_mode);
                self.client.send_media(self.chat_id, media, caption, parse_mode, self.options).await
            }
        }

        send_builder!($builder);
    };
}
pub(crate) use send_media;

impl SendOptions {
    /// Refuses the options no send through `client` can carry.
    pub(crate) fn validate(&self, client: &Client) -> Result<()> {
        ReplyMarkup::validate_option(self.reply_markup.as_ref())?;
        // Checked here because the bridge can't: every TL request carries a random_id, chosen or not.
        #[cfg(feature = "bot-api")]
        if self.random_id.is_some() && client.0.bot_api.is_some() {
            return Err(crate::bot_api::bridge::unsupported("setting a message's random_id"));
        }
        #[cfg(not(feature = "bot-api"))]
        let _ = client;
        Ok(())
    }

    /// The `random_id` of the message at `position` of the call, counted from 0. Telegram drops a second message
    /// with the same one, so retries can't double-send.
    pub(crate) fn random_id(&self, position: usize) -> i64 {
        match self.random_id {
            Some(first) => first.wrapping_add(RANDOM_ID_STEP.wrapping_mul(position as i64)),
            None => i64::from_le_bytes(random()),
        }
    }

    /// The forum topic to name. Per messages.sendMessage, the General topic (id 1) never is.
    pub(crate) fn thread(&self) -> Option<i32> {
        self.message_thread_id.filter(|&id| id != 1)
    }

    pub(crate) async fn input_reply_to(
        &self,
        client: &Client,
        chat_id: i64,
        thread: Option<i32>,
    ) -> Result<Option<base::InputReplyTo>> {
        let monoforum_peer_id = match &self.direct_messages_topic_id {
            Some(user) => Some(client.resolve(user).await?.1),
            None => None,
        };
        let reply = match (&self.reply_to, thread) {
            (Some(reply), _) => reply.write(client, chat_id).await?,
            (None, Some(thread)) => ReplyParameters::new(thread).write(client, chat_id).await?,
            (None, None) => {
                let Some(monoforum_peer_id) = monoforum_peer_id else { return Ok(None) };
                let reply = types::InputReplyToMonoForum { monoforum_peer_id };
                return Ok(Some(base::InputReplyTo::InputReplyToMonoForum(Box::new(reply))));
            }
        };
        // inputReplyToStory has no topic or direct-messages field, so a story reply goes out as written.
        let base::InputReplyTo::InputReplyToMessage(mut reply) = reply else { return Ok(Some(reply)) };
        // top_msg_id is set only when replying to another message in the topic. The Bot API bridge can't tell a
        // private chat's topic from a reply otherwise, so there a send into one names it in both fields.
        #[cfg(feature = "bot-api")]
        let private_topic = chat_id > 0 && self.reply_to.is_none() && client.0.bot_api.is_some();
        #[cfg(not(feature = "bot-api"))]
        let private_topic = false;
        reply.top_msg_id = thread.filter(|&id| private_topic || id != reply.reply_to_msg_id);
        reply.monoforum_peer_id = monoforum_peer_id;
        Ok(Some(base::InputReplyTo::InputReplyToMessage(reply)))
    }
}

impl Client {
    pub(crate) async fn send_media(
        &self,
        chat_id: impl Into<PeerRef>,
        media: base::InputMedia,
        caption: impl Into<Text>,
        parse_mode: Option<ParseMode>,
        options: SendOptions,
    ) -> Result<Message> {
        let (message, entities) = self.write_text(caption.into(), parse_mode).await?;
        let text = (message, (!entities.is_empty()).then_some(entities));
        self.send_parsed(chat_id, Some(media), text, None, options).await
    }

    pub(crate) async fn send_parsed(
        &self,
        chat_id: impl Into<PeerRef>,
        media: Option<base::InputMedia>,
        (message, entities): (String, Option<Vec<base::MessageEntity>>),
        rich_message: Option<base::InputRichMessage>,
        options: SendOptions,
    ) -> Result<Message> {
        let (chat_id, peer) = self.resolve(&chat_id.into()).await?;
        let in_topic = options.thread().is_some();
        let reply_to = options.input_reply_to(self, chat_id, options.thread()).await?;
        let random_id = options.random_id(0);
        let reply_markup = ReplyMarkup::write_option(options.reply_markup.as_ref(), self).await?;
        let suggested_post = options.suggested_post_parameters.map(SuggestedPostParameters::write);
        let connection_id = options.business_connection_id;
        let paid = options.allow_paid_broadcast;
        let me = self.0.me.lock().unwrap().id;
        // The message as the request describes it, for a short "sent" reply that carries little more than its id.
        macro_rules! sent {
            ($request:ident) => {
                types::Message {
                    silent: $request.silent,
                    noforwards: $request.noforwards,
                    invert_media: $request.invert_media,
                    reply_to: $request.reply_to.and_then(|reply| Message::reply_header(reply, me, in_topic)),
                    reply_markup: $request.reply_markup,
                    effect: $request.effect,
                    paid_message_stars: $request.allow_paid_stars,
                    ..Message::request(chat_id, $request.message, $request.entities)
                }
            };
        }
        let (updates, sent, rich_message) = match media {
            Some(media) => {
                let request = functions::messages::SendMedia {
                    silent: options.disable_notification,
                    background: false,
                    clear_draft: false,
                    noforwards: options.protect_content,
                    update_stickersets_order: false,
                    invert_media: options.invert_media,
                    allow_paid_floodskip: options.allow_paid_broadcast,
                    transcribed: false,
                    peer,
                    reply_to,
                    media,
                    message,
                    transcription_timestamps: None,
                    random_id,
                    reply_markup,
                    entities,
                    schedule_date: options.schedule_date,
                    schedule_repeat_period: options.schedule_repeat_period,
                    send_as: None,
                    quick_reply_shortcut: None,
                    effect: options.message_effect_id,
                    allow_paid_stars: options.paid_message_star_count,
                    suggested_post,
                };
                let (updates, request) =
                    self.invoke_business_for_chat(chat_id, paid, connection_id.as_deref(), request).await?;
                (updates, sent!(request), None)
            }
            None => {
                let request = functions::messages::SendMessage {
                    no_webpage: options.no_webpage,
                    silent: options.disable_notification,
                    background: false,
                    clear_draft: false,
                    noforwards: options.protect_content,
                    update_stickersets_order: false,
                    invert_media: options.invert_media,
                    allow_paid_floodskip: options.allow_paid_broadcast,
                    peer,
                    reply_to,
                    message,
                    random_id,
                    reply_markup,
                    entities,
                    schedule_date: options.schedule_date,
                    schedule_repeat_period: options.schedule_repeat_period,
                    send_as: None,
                    quick_reply_shortcut: None,
                    effect: options.message_effect_id,
                    allow_paid_stars: options.paid_message_star_count,
                    suggested_post,
                    rich_message,
                };
                let (updates, request) =
                    self.invoke_business_for_chat(chat_id, paid, connection_id.as_deref(), request).await?;
                let rich_message = request.rich_message;
                (updates, sent!(request), rich_message)
            }
        };
        let Some(rich_message) = rich_message else { return Message::from_updates(self, updates, sent) };
        // A short "sent" reply has no rich message, so it is rebuilt from the request, minus photos and documents.
        let (text, sent_rich) = RichMessage::sent(rich_message);
        let sent = types::Message { message: text, entities: None, ..sent };
        let mut message = Message::from_updates(self, updates, sent)?;
        if message.rich_message.is_none() {
            message.rich_message = sent_rich;
        }
        Ok(message)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
    use crate::client::Me;
    use crate::dispatcher::Entities;
    use crate::dispatcher::cache::Caches;
    use crate::raw::Serializable;
    use crate::session::{ChatRateLimits, RateCategory, RateLimiter, RateLimits};
    use crate::types::{CallbackQuery, InlineKeyboardButton, InlineKeyboardMarkup, Text};
    use crate::utils::get_peer;

    const GROUP: i64 = -5;

    fn message(reply: Option<base::InputReplyTo>) -> types::InputReplyToMessage {
        match reply {
            Some(base::InputReplyTo::InputReplyToMessage(m)) => *m,
            other => panic!("not a message reply: {other:?}"),
        }
    }

    async fn written(client: &Client, options: SendOptions) -> Option<base::InputReplyTo> {
        options.input_reply_to(client, GROUP, options.thread()).await.unwrap()
    }

    async fn topic(client: &Client, reply: Option<i32>, thread: Option<i32>) -> Option<(i32, Option<i32>)> {
        let reply_to = reply.map(ReplyParameters::new);
        let options = SendOptions { reply_to, message_thread_id: thread, ..Default::default() };
        let m = message(Some(written(client, options).await?));
        Some((m.reply_to_msg_id, m.top_msg_id))
    }

    #[tokio::test]
    async fn topics_follow_the_send_message_rules() {
        let client = &Client::offline();
        assert_eq!(topic(client, None, None).await, None);
        assert_eq!(topic(client, None, Some(1)).await, None);
        assert_eq!(topic(client, None, Some(7)).await, Some((7, None)));
        assert_eq!(topic(client, Some(9), Some(7)).await, Some((9, Some(7))));
        assert_eq!(topic(client, Some(7), Some(7)).await, Some((7, None)));
        assert_eq!(topic(client, Some(9), Some(1)).await, Some((9, None)));
    }

    #[tokio::test]
    async fn reply_parameters_fill_quote_task_and_other_chat() {
        let client = &Client::offline();
        let reply = ReplyParameters::new(4).chat_id(-6).quote("<b>hi</b>").quote_position(2).checklist_task_id(3);
        let m = message(written(client, SendOptions { reply_to: Some(reply), ..Default::default() }).await);
        let other_chat = base::InputPeer::InputPeerChat(types::InputPeerChat { chat_id: 6 });
        assert_eq!((m.reply_to_msg_id, m.quote_offset, m.todo_item_id), (4, Some(2), Some(3)));
        assert_eq!((m.quote_text.as_deref(), m.reply_to_peer_id), (Some("<b>hi</b>"), Some(other_chat)));

        let reply = ReplyParameters::new(4).chat_id(GROUP).quote("<b>hi</b>").quote_parse_mode(ParseMode::Html);
        let m = message(written(client, SendOptions { reply_to: Some(reply), ..Default::default() }).await);
        assert_eq!((m.quote_text.as_deref(), m.reply_to_peer_id), (Some("hi"), None));
        assert_eq!(m.quote_entities.map(|e| e.len()), Some(1));
    }

    #[tokio::test]
    async fn unset_parse_modes_use_the_client_default() {
        let client = Client::offline();
        client.set_parse_mode(ParseMode::Html);
        let (text, entities) = client.write_text("<b>hi</b>".into(), None).await.unwrap();
        assert_eq!((text.as_str(), entities.len()), ("hi", 1));
        let (text, entities) = client.write_text("<b>hi</b>".into(), Some(ParseMode::Disabled)).await.unwrap();
        assert_eq!((text.as_str(), entities.len()), ("<b>hi</b>", 0));
        let (text, entities) = client.write_text(Text::new().plain("<b>hi</b>"), None).await.unwrap();
        assert_eq!((text.as_str(), entities.len()), ("<b>hi</b>", 0));
        let (text, entities) = client.write_text(Text::from_html("&lt;b&gt;"), None).await.unwrap();
        assert_eq!((text.as_str(), entities.len()), ("<b>", 0));

        let reply = Some(ReplyParameters::new(4).quote("<b>hi</b>"));
        let m = message(written(&client, SendOptions { reply_to: reply, ..Default::default() }).await);
        assert_eq!(m.quote_text.as_deref(), Some("hi"));
    }

    #[tokio::test]
    async fn direct_messages_topics_name_the_user() {
        let client = &Client::offline();
        let user = base::InputPeer::InputPeerUser(Box::new(types::InputPeerUser { user_id: 42, access_hash: 1 }));
        client.0.peers.lock().unwrap().insert(42, user.clone());

        let options = SendOptions { direct_messages_topic_id: Some(42.into()), ..Default::default() };
        let topic = types::InputReplyToMonoForum { monoforum_peer_id: user.clone() };
        let expected = base::InputReplyTo::InputReplyToMonoForum(Box::new(topic));
        assert_eq!(written(client, options).await, Some(expected));

        let reply_to = Some(ReplyParameters::new(3));
        let options = SendOptions { reply_to, direct_messages_topic_id: Some(42.into()), ..Default::default() };
        let m = message(written(client, options).await);
        assert_eq!((m.reply_to_msg_id, m.monoforum_peer_id), (3, Some(user)));
    }

    #[tokio::test]
    async fn a_story_reply_ignores_topic_and_direct_messages() {
        let client = &Client::offline();
        let user = base::InputPeer::InputPeerUser(Box::new(types::InputPeerUser { user_id: 42, access_hash: 1 }));
        client.0.peers.lock().unwrap().insert(42, user.clone());

        let options = SendOptions {
            reply_to: Some(ReplyParameters::story(42, 8)),
            message_thread_id: Some(7),
            direct_messages_topic_id: Some(42.into()),
            ..Default::default()
        };
        let story = types::InputReplyToStory { peer: user, story_id: 8 };
        assert_eq!(written(client, options).await, Some(base::InputReplyTo::InputReplyToStory(Box::new(story))));
    }

    #[tokio::test]
    async fn a_short_sent_reply_keeps_what_the_request_carried() {
        let short = base::Updates::UpdateShortSentMessage(Box::new(types::UpdateShortSentMessage {
            out: true,
            id: 9,
            pts: 0,
            pts_count: 0,
            date: 0,
            media: None,
            entities: None,
            ttl_period: None,
        }));
        let (mut client, _rx) = Client::scripted_raw(vec![Ok(short.to_bytes())]);
        Arc::get_mut(&mut client.0).unwrap().caches = Caches::new(10, 0);
        *client.0.me.lock().unwrap() = Me { id: 42, is_bot: true, premium: None, username: Some("bot".into()) };
        let user = base::InputPeer::InputPeerUser(Box::new(types::InputPeerUser { user_id: 7, access_hash: 1 }));
        client.0.peers.lock().unwrap().insert(7, user);

        let keyboard = InlineKeyboardMarkup::new([vec![InlineKeyboardButton::callback("Go", "go")]]);
        let sent = client
            .send_message(7, "hi")
            .reply_to(ReplyParameters::new(3).quote("hi"))
            .protect_content()
            .disable_notification()
            .message_effect_id(5)
            .reply_markup(keyboard.clone())
            .await
            .unwrap();
        let check = |m: &Message| {
            assert_eq!(m.reply_markup(), Some(ReplyMarkup::Inline(keyboard.clone())));
            assert_eq!((m.reply_to_message_id, m.quote.as_ref().map(|q| q.text.as_str())), (Some(3), Some("hi")));
            assert!(m.has_protected_content && m.silent);
            assert_eq!(m.effect_id, Some(5));
            let from = m.from_user.as_deref().unwrap();
            assert_eq!((from.id, from.is_bot, from.is_self, from.username.as_deref()), (42, true, true, Some("bot")));
        };
        check(&sent);

        // A press on the keyboard reads the message back from the cache.
        let press = types::UpdateBotCallbackQuery {
            query_id: 1,
            user_id: 7,
            peer: get_peer(7),
            msg_id: 9,
            chat_instance: 3,
            data: Some(b"go".to_vec()),
            game_short_name: None,
        };
        let query = CallbackQuery::parse(&client, &press, &Entities::default());
        check(&query.message().await.unwrap().unwrap());
    }

    #[tokio::test]
    async fn a_repeated_send_keeps_the_chosen_random_id() {
        let (client, mut rx) = Client::recording_raw();
        let peer = || base::InputPeer::InputPeerChat(types::InputPeerChat { chat_id: 5 });
        let expected = functions::messages::SendMessage::new(peer(), "hi".into(), 42).to_bytes();
        for _ in 0..2 {
            let _ = client.send_message(GROUP, "hi").random_id(42).await;
            assert_eq!(rx.try_recv().expect("no request sent"), expected);
        }

        let _ = client.send_dice(GROUP).random_id(-1).await;
        let dice = types::InputMediaDice { emoticon: "🎲".into() };
        let dice = base::InputMedia::InputMediaDice(Box::new(dice));
        let expected = functions::messages::SendMedia::new(peer(), dice, String::new(), -1).to_bytes();
        assert_eq!(rx.try_recv().expect("no request sent"), expected);
    }

    #[cfg(feature = "bot-api")]
    #[tokio::test]
    async fn a_chosen_random_id_is_refused_over_the_bot_api() {
        use crate::bot_api::{BotApi, Transport, Unsupported};
        let (mut client, _rx) = Client::recording_raw();
        let (updates, _updates_rx) = tokio::sync::mpsc::channel(1);
        let transport = Transport::new(BotApi::builder("1:token").build().unwrap(), updates, client.0.events.clone());
        Arc::get_mut(&mut client.0).unwrap().bot_api = Some(Arc::new(transport));
        let error = client.send_message(GROUP, "hi").random_id(42).await.unwrap_err();
        assert_eq!(error.downcast_ref::<Unsupported>().map(Unsupported::what), Some("setting a message's random_id"));
    }

    #[cfg(feature = "bot-api")]
    #[tokio::test]
    async fn a_private_chat_s_topic_is_told_apart_from_a_reply_for_the_bot_api() {
        use crate::bot_api::{BotApi, Transport};
        use crate::types::ReplyParameters;
        let (mut client, _rx) = Client::recording_raw();
        let ids = async |client: &Client, chat_id: i64, reply_to: Option<ReplyParameters>| {
            let options = crate::methods::SendOptions { reply_to, ..Default::default() };
            let reply = options.input_reply_to(client, chat_id, Some(50)).await.unwrap();
            let Some(base::InputReplyTo::InputReplyToMessage(reply)) = reply else { panic!("no message named") };
            (reply.reply_to_msg_id, reply.top_msg_id)
        };
        assert_eq!(ids(&client, 7, None).await, (50, None), "over MTProto the topic goes as a reply");

        let (updates, _updates_rx) = tokio::sync::mpsc::channel(1);
        let transport = Transport::new(BotApi::builder("1:token").build().unwrap(), updates, client.0.events.clone());
        Arc::get_mut(&mut client.0).unwrap().bot_api = Some(Arc::new(transport));
        assert_eq!(ids(&client, 7, None).await, (50, Some(50)), "a topic of a private chat");
        assert_eq!(ids(&client, 7, Some(ReplyParameters::new(50))).await, (50, None), "a reply to message 50");
        assert_eq!(ids(&client, 7, Some(ReplyParameters::new(51))).await, (51, Some(50)), "a reply in the topic");
        assert_eq!(ids(&client, GROUP, None).await, (50, None), "a topic of a group");
    }

    #[tokio::test]
    async fn a_message_takes_a_token_of_its_chat() {
        let (mut client, mut rx) = Client::recording_raw();
        // A private chat's bucket refills slowly, so the token the send took is still missing afterwards.
        let limits = RateLimits::default().per_chat(ChatRateLimits::default().private(0.001, 1.0));
        Arc::get_mut(&mut client.0).unwrap().limiter = Some(RateLimiter::new(&limits));
        let user = types::InputPeerUser { user_id: 7, access_hash: 1 };
        client.0.peers.lock().unwrap().insert(7, base::InputPeer::InputPeerUser(Box::new(user)));

        let _ = client.send_message(7, "hi").await;
        assert!(rx.try_recv().is_ok(), "no request sent");
        let limiter = client.rate_limiter().unwrap();
        assert_eq!(limiter.tracked_chats(), 1);
        assert!(!limiter.try_acquire_chat(RateCategory::Message, 7), "the send took no token of its chat");
        assert!(limiter.try_acquire_chat(RateCategory::Message, 8), "another chat was held back");
    }

    #[tokio::test]
    async fn a_bots_paid_broadcast_skips_the_global_bucket() {
        let (mut client, mut rx) = Client::recording_raw();
        let limits = RateLimits::default()
            .limit(RateCategory::Global, 0.001, 1.0)
            .per_chat(ChatRateLimits::default().private(1000.0, 1000.0));
        Arc::get_mut(&mut client.0).unwrap().limiter = Some(RateLimiter::new(&limits));
        let user = types::InputPeerUser { user_id: 7, access_hash: 1 };
        client.0.peers.lock().unwrap().insert(7, base::InputPeer::InputPeerUser(Box::new(user)));
        client.rate_limiter().unwrap().acquire(RateCategory::Global).await;
        let wait = Duration::from_millis(100);

        let _ = tokio::time::timeout(wait, client.send_message(7, "hi").allow_paid_broadcast().into_future()).await;
        assert!(rx.try_recv().is_ok(), "a bot's paid broadcast waited on the global bucket");
        let _ = tokio::time::timeout(wait, client.send_message(7, "hi").into_future()).await;
        assert!(rx.try_recv().is_err(), "a plain message skipped the global bucket");

        // A user can't pay to go over the broadcast limit, so the flag skips nothing for one.
        client.0.me.lock().unwrap().is_bot = false;
        let _ = tokio::time::timeout(wait, client.send_message(7, "hi").allow_paid_broadcast().into_future()).await;
        assert!(rx.try_recv().is_err(), "a user's paid broadcast skipped the global bucket");
    }
}

#[cfg(test)]
mod repeat_tests {
    use crate::Client;
    use crate::raw::{Identifiable, base, functions, types};

    #[tokio::test]
    async fn schedule_repeat_period_reaches_the_request() {
        let (client, mut rx) = Client::recording_raw();
        let user = types::InputPeerUser { user_id: 7, access_hash: 1 };
        client.0.peers.lock().unwrap().insert(7, base::InputPeer::InputPeerUser(Box::new(user)));

        let _ = client.send_message(7, "hi").schedule_date(1_900_000_000).schedule_repeat_period(86_400).await;
        let body = rx.try_recv().expect("no request sent");
        let constructor = u32::from_le_bytes(body[..4].try_into().unwrap());
        assert_eq!(constructor, functions::messages::SendMessage::CONSTRUCTOR_ID);
        // flags: schedule_date (10), schedule_repeat_period (24).
        assert_eq!(u32::from_le_bytes(body[4..8].try_into().unwrap()), 1 << 10 | 1 << 24);

        let _ = client.send_message(7, "hi").schedule_date(1_900_000_000).await;
        let body = rx.try_recv().expect("no request sent");
        assert_eq!(u32::from_le_bytes(body[4..8].try_into().unwrap()), 1 << 10);
    }
}
