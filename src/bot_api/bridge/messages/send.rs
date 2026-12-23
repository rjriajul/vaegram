//! Sends that carry no file: places, contacts, dice, polls, checklists, games and widgets (`messages.sendMedia`),
//! drafts, rich messages and copies of several messages at once.

use serde_json::{Map, Value, json};

use super::json::{checklist, flag, live, place, put_text, rich_message, text, venue};
use super::updates_of;
use crate::Client;
use crate::bot_api::bridge::{Transport, options, reply_parameters, unsupported};
use crate::bot_api::client::invalid;
use crate::bot_api::convert::{self, Peers, int};
use crate::bot_api::media::Files;
use crate::bot_api::raw::types as bot;
use crate::enums::{MediaKind, ParseMode};
use crate::errors::{Error, Result};
use crate::methods::SendOptions;
use crate::raw::{Serializable, base, functions as f, types};
use crate::session::internals::now;
use crate::types::{FileSource, InputMedia, Message, PeerRef, ReplyMarkup, RichMessage, Text};
use crate::utils::{get_peer, get_peer_id};

/// Why a checklist without a business connection fails before any request.
pub(super) const CHECKLISTS: &str =
    "over the Bot API, bots send and edit checklists only through a business connection";

impl Transport {
    /// `messages.sendMedia` with media that holds no file: `sendLocation`, `sendVenue`, `sendContact`, `sendDice`,
    /// `sendPoll`, `sendChecklist`, `sendGame`, `sendWidget` and `sendSharedWidget`; a chosen link preview goes as a
    /// `sendMessage` with its `link_preview_options`. `None` for other media, which another group or a friendly
    /// method's own branch sends.
    ///
    /// Not carried: a poll's files (a place or a link is), a game named by id, and the options the Bot API lacks
    /// (see [`media_send_fields`](Self::media_send_fields)).
    pub(super) async fn send_media_request(
        &self,
        r: f::messages::SendMedia,
        business: Option<&str>,
    ) -> Result<Option<Vec<u8>>> {
        use base::InputMedia as M;
        let me = self.me();
        let mut body = Map::new();
        let method = match &r.media {
            M::InputMediaGeoPoint(m) => {
                place(&mut body, &m.geo_point)?;
                "sendLocation"
            }
            M::InputMediaGeoLive(m) => {
                place(&mut body, &m.geo_point)?;
                live(&mut body, m);
                "sendLocation"
            }
            M::InputMediaVenue(m) => {
                venue(&mut body, m)?;
                "sendVenue"
            }
            M::InputMediaContact(m) => {
                body.insert("phone_number".into(), m.phone_number.clone().into());
                body.insert("first_name".into(), m.first_name.clone().into());
                if !m.last_name.is_empty() {
                    body.insert("last_name".into(), m.last_name.clone().into());
                }
                if !m.vcard.is_empty() {
                    body.insert("vcard".into(), m.vcard.clone().into());
                }
                "sendContact"
            }
            M::InputMediaDice(m) => {
                body.insert("emoji".into(), m.emoticon.clone().into());
                "sendDice"
            }
            M::InputMediaPoll(m) => {
                poll(&mut body, m, me)?;
                "sendPoll"
            }
            // A chosen link preview is a web page media over MTProto; the Bot API sends it as a text message that
            // names the preview in `link_preview_options`, as an edit does.
            M::InputMediaWebPage(page) => {
                if let Some(preview) = link_preview_json(Some(&**page), false, r.invert_media) {
                    body.insert("link_preview_options".into(), preview);
                }
                put_text(&mut body, ("text", "entities"), &r.message, r.entities.as_deref(), me);
                "sendMessage"
            }
            M::InputMediaTodo(m) => {
                if business.is_none() {
                    return Err(Error::InvalidArgument(CHECKLISTS));
                }
                body.insert("checklist".into(), checklist(&m.todo, me));
                "sendChecklist"
            }
            M::InputMediaGame(m) => {
                let base::InputGame::InputGameShortName(game) = &m.id else {
                    return Err(unsupported("games named by id"));
                };
                body.insert("game_short_name".into(), game.short_name.clone().into());
                "sendGame"
            }
            M::InputMediaWidget(m) => {
                body.insert("html".into(), m.html.clone().into());
                if m.width > 0 {
                    body.insert("width".into(), m.width.into());
                }
                if m.height > 0 {
                    body.insert("height".into(), m.height.into());
                }
                if let Some(data) = &m.public_data {
                    body.insert("public_data".into(), data.clone().into());
                }
                if let Some(data) = &m.chat_data {
                    body.insert("chat_data".into(), data.clone().into());
                }
                flag(&mut body, "allow_queries", m.allow_queries);
                flag(&mut body, "is_shared", m.shared_widget);
                widget_caption(&mut body, &r, me);
                "sendWidget"
            }
            M::InputMediaWidgetId(m) => {
                body.insert("widget_id".into(), m.widget_id.to_string().into());
                if let Some(data) = &m.chat_data {
                    body.insert("chat_data".into(), data.clone().into());
                }
                widget_caption(&mut body, &r, me);
                "sendSharedWidget"
            }
            _ => return Ok(None),
        };
        self.media_send_fields(&mut body, &r, business)?;
        let sent = self.call(method, Value::Object(body)).await?;
        Ok(Some(self.updates(vec![sent], false)?.to_bytes()))
    }

    /// The fields every send of `messages.sendMedia` shares: the chat, business connection, flags, reply, keyboard
    /// and effect. Scheduling, sending as another chat or to quick replies, paid messages and suggested posts have
    /// no Bot API counterpart here and fail.
    fn media_send_fields(
        &self,
        body: &mut Map<String, Value>,
        r: &f::messages::SendMedia,
        business: Option<&str>,
    ) -> Result<()> {
        if r.schedule_date.is_some() {
            return Err(unsupported("scheduled messages"));
        }
        if r.send_as.is_some() || r.quick_reply_shortcut.is_some() {
            return Err(unsupported("sending as another chat or to quick replies"));
        }
        if r.allow_paid_stars.is_some() || r.suggested_post.is_some() {
            return Err(unsupported("paid messages and suggested posts"));
        }
        let me = self.me();
        body.insert("chat_id".into(), self.chat_id(&r.peer)?.into());
        if let Some(id) = business {
            body.insert("business_connection_id".into(), id.into());
        }
        options(body, r.silent, r.noforwards, r.allow_paid_floodskip);
        if let Some(reply) = &r.reply_to {
            reply_parameters(body, reply, me)?;
        }
        if let Some(markup) = &r.reply_markup {
            body.insert("reply_markup".into(), convert::markup_json(markup, me)?);
        }
        if let Some(effect) = r.effect {
            body.insert("message_effect_id".into(), effect.to_string().into());
        }
        Ok(())
    }

    /// `send_message_draft` and `send_rich_message_draft`: `sendMessageDraft` or `sendRichMessageDraft` for the draft
    /// action of `messages.setTyping`, which the core bridge sends as a plain chat action.
    pub(crate) async fn send_message_draft(&self, r: f::messages::SetTyping) -> Result<()> {
        use base::SendMessageAction as A;
        let me = self.me();
        let mut body = Map::new();
        body.insert("chat_id".into(), self.chat_id(&r.peer)?.into());
        if let Some(top) = r.top_msg_id {
            body.insert("message_thread_id".into(), top.into());
        }
        let (method, can_stop, keep_on_stop) = match &r.action {
            A::SendMessageTextDraftAction(a) => {
                body.insert("draft_id".into(), a.random_id.into());
                let (draft, entities) = text(&a.text, me);
                body.insert("text".into(), draft);
                if let Some(entities) = entities {
                    body.insert("entities".into(), entities);
                }
                ("sendMessageDraft", a.can_stop, a.keep_on_stop)
            }
            A::InputSendMessageRichMessageDraftAction(a) => {
                body.insert("draft_id".into(), a.random_id.into());
                body.insert("rich_message".into(), rich_message(&a.rich_message)?);
                ("sendRichMessageDraft", a.can_stop, a.keep_on_stop)
            }
            _ => return Err(unsupported("this chat action")),
        };
        flag(&mut body, "can_stop", can_stop);
        flag(&mut body, "keep_on_stop", keep_on_stop);
        self.call(method, Value::Object(body)).await?;
        Ok(())
    }

    /// `send_rich_message`: `sendRichMessage`. The core bridge refuses a `messages.sendMessage` with a rich message,
    /// so the friendly method comes here with its options. The message returned carries the text of the rich
    /// message; a rich message written in HTML or Markdown isn't parsed back into blocks, as over MTProto.
    pub(crate) async fn send_rich_message(
        &self,
        client: &Client,
        chat: &PeerRef,
        rich: base::InputRichMessage,
        options: SendOptions,
    ) -> Result<Message> {
        let chat_id = match chat {
            PeerRef::Id(id) => *id,
            other => client.resolve(other).await?.0,
        };
        let mut body = self.friendly_send_fields(client, chat_id, &options).await?;
        body.insert("rich_message".into(), rich_message(&rich)?);
        let sent = self.call("sendRichMessage", Value::Object(body)).await?;
        let (text, sent_rich) = RichMessage::sent(rich);
        let mut peers = Peers::new(self.me());
        let mut raw = self.sent_message(sent, &mut peers)?;
        if raw.message.is_empty() {
            raw.message = text;
        }
        let updates = updates_of(vec![convert::message_update(raw, false)], peers);
        let updates = base::Updates::Updates(Box::new(updates));
        let mut message = Message::from_updates(client, updates, Message::request(chat_id, String::new(), None))?;
        if message.rich_message.is_none() {
            message.rich_message = sent_rich;
        }
        Ok(message)
    }

    /// The fields a friendly send's options give: the chat, topic, business connection, flags, reply, keyboard and
    /// effect. The ones with no Bot API counterpart here fail.
    async fn friendly_send_fields(
        &self,
        client: &Client,
        chat_id: i64,
        options: &SendOptions,
    ) -> Result<Map<String, Value>> {
        if options.schedule_date.is_some() {
            return Err(unsupported("scheduled messages"));
        }
        if options.paid_message_star_count.is_some() || options.suggested_post_parameters.is_some() {
            return Err(unsupported("paid messages and suggested posts"));
        }
        if options.direct_messages_topic_id.is_some() {
            return Err(unsupported("sending into a direct messages topic"));
        }
        let me = self.me();
        let mut body = Map::new();
        body.insert("chat_id".into(), chat_id.into());
        if let Some(id) = &options.business_connection_id {
            body.insert("business_connection_id".into(), id.clone().into());
        }
        if let Some(thread) = options.thread() {
            body.insert("message_thread_id".into(), thread.into());
        }
        let (silent, protect, paid) =
            (options.disable_notification, options.protect_content, options.allow_paid_broadcast);
        self::options(&mut body, silent, protect, paid);
        if let Some(reply) = &options.reply_to {
            reply_parameters(&mut body, &reply.write(client, chat_id).await?, me)?;
        }
        if let Some(markup) = ReplyMarkup::write_option(options.reply_markup.as_ref(), client).await? {
            body.insert("reply_markup".into(), convert::markup_json(&markup, me)?);
        }
        if let Some(effect) = options.message_effect_id {
            body.insert("message_effect_id".into(), effect.to_string().into());
        }
        Ok(body)
    }

    /// `copy_messages`: one `copyMessages` for all of them, where the TL forward that drops the author would copy
    /// them one by one and answer with no ids. The Bot API wants the ids in increasing order and leaves out the
    /// messages it can't copy; the copies' ids come back in the order of `r.id` when none was left out, else in
    /// increasing order of the originals.
    pub(crate) async fn copy_messages(&self, r: &f::messages::ForwardMessages) -> Result<Vec<i32>> {
        if r.schedule_date.is_some() || r.send_as.is_some() || r.quick_reply_shortcut.is_some() {
            return Err(unsupported("scheduled copies, copies as another chat or to quick replies"));
        }
        if r.reply_to.is_some() || r.effect.is_some() || r.allow_paid_floodskip || r.video_timestamp.is_some() {
            return Err(unsupported("replies, effects, paid broadcasts and video start times in batch copies"));
        }
        if r.allow_paid_stars.is_some() || r.suggested_post.is_some() {
            return Err(unsupported("paid messages and suggested posts"));
        }
        let to = self.chat_id(&r.to_peer)?;
        let mut ids = r.id.clone();
        ids.sort_unstable();
        ids.dedup();
        let mut body = Map::new();
        body.insert("chat_id".into(), to.into());
        body.insert("from_chat_id".into(), self.chat_id(&r.from_peer)?.into());
        body.insert("message_ids".into(), ids.clone().into());
        if let Some(top) = r.top_msg_id {
            body.insert("message_thread_id".into(), top.into());
        }
        options(&mut body, r.silent, r.noforwards, false);
        flag(&mut body, "remove_caption", r.drop_media_captions);
        let copied = self.call("copyMessages", Value::Object(body)).await?;
        let copied: Vec<bot::MessageId> = serde_json::from_value(copied).map_err(invalid)?;
        let copies: Vec<i32> = copied.iter().map(|m| int(m.message_id)).collect();
        for &id in &copies {
            let mut raw = types::Message::new(id, get_peer(to), int(now()), String::new());
            raw.out = true;
            self.saw(&raw);
        }
        if copies.len() != ids.len() {
            return Ok(copies);
        }
        Ok(r.id.iter().filter_map(|id| copies.get(ids.binary_search(id).ok()?).copied()).collect())
    }

    /// `ephemeral.sendMessage`: `sendMessage` with `ephemeral_message_parameters`, or `sendRichMessage` when the
    /// message is a rich one, which has no `text` field. Without a chat, the message is in the private chat with its
    /// receiver; without a receiver either, it answers the press of a button on an inline or guest message, and
    /// Telegram takes both from the press. Its answer is read back as the ephemeral message it sent.
    pub(super) async fn send_ephemeral(&self, r: f::ephemeral::SendMessage, business: Option<&str>) -> Result<Vec<u8>> {
        if r.welcome {
            return Err(unsupported("welcome messages"));
        }
        if r.media.is_some() {
            return Err(unsupported("ephemeral messages with media"));
        }
        let me = self.me();
        let receiver = match (&r.peer, &r.receiver_id, r.query_id) {
            (None, base::InputUser::InputUserEmpty, Some(_)) => None,
            (_, user, _) => Some(convert::input_user_id(user, me).ok_or(Error::InvalidArgument("no such user"))?),
        };
        // An answer to a press that names no chat names no receiver either: Telegram takes them from the press, and
        // refuses such a request that does name them with PEER_ID_INVALID.
        let named = receiver.filter(|_| r.peer.is_some() || r.query_id.is_none());
        let chat_id = match &r.peer {
            Some(peer) => Some(self.chat_id(peer)?),
            None => named,
        };
        let mut body = Map::new();
        if let Some(chat_id) = chat_id {
            body.insert("chat_id".into(), chat_id.into());
        }
        if let Some(connection) = business {
            body.insert("business_connection_id".into(), connection.into());
        }
        // `sendMessage` has no `rich_message` field and `sendRichMessage` has no `text`: each takes its own body.
        let method = if let Some(rich) = &r.rich_message {
            body.insert("rich_message".into(), rich_message(rich)?);
            "sendRichMessage"
        } else {
            put_text(&mut body, ("text", "entities"), &r.message, r.entities.as_deref(), me);
            "sendMessage"
        };
        flag(&mut body, "protect_content", r.noforwards);
        if let Some(markup) = &r.reply_markup {
            body.insert("reply_markup".into(), convert::markup_json(markup, me)?);
        }
        match &r.reply_to {
            Some(reply @ base::InputReplyTo::InputReplyToMessage(_)) => reply_parameters(&mut body, reply, me)?,
            Some(base::InputReplyTo::InputReplyToEphemeralMessage(reply)) => {
                body.insert("reply_parameters".into(), json!({ "ephemeral_message_id": reply.id }));
            }
            Some(_) => return Err(unsupported("replies to stories or in direct messages topics")),
            None => {}
        }
        let mut parameters = Map::new();
        if let Some(receiver) = named {
            parameters.insert("receiver_user_id".into(), receiver.into());
        }
        if let Some(query_id) = r.query_id {
            parameters.insert("callback_query_id".into(), query_id.to_string().into());
        }
        if r.anchor {
            parameters.insert("replace_callback_query_message".into(), true.into());
        }
        body.insert("ephemeral_message_parameters".into(), Value::Object(parameters));
        let sent = self.call(method, Value::Object(body)).await?;
        // An ephemeral message's `message_id` is 0; edits and deletes name it by this one.
        let id = sent["ephemeral_message_id"].as_i64().map(int);
        let receiver = receiver.or_else(|| sent["receiver_user"]["id"].as_i64());
        let mut peers = Peers::new(me);
        let raw = self.sent_message(sent, &mut peers)?;
        let chat_id = get_peer_id(&raw.peer_id);
        let message = types::EphemeralMessage {
            out: true,
            welcome_template: false,
            invert_media: r.invert_media,
            noforwards: r.noforwards,
            transcribed: false,
            id: id.unwrap_or(raw.id),
            from_id: get_peer(me),
            peer_id: Some(raw.peer_id),
            // An answer that doesn't say who received it still tells in a private chat; 0 is nobody.
            receiver_id: receiver.unwrap_or(chat_id.max(0)),
            top_msg_id: None,
            date: raw.date,
            message: raw.message,
            transcription_timestamps: None,
            entities: raw.entities,
            media: raw.media,
            reply_markup: raw.reply_markup,
            reply_to: raw.reply_to,
            rich_message: None,
            chat_instance: None,
            anchor_msg_id: None,
        };
        let message = base::EphemeralMessage::EphemeralMessage(Box::new(message));
        let update = base::Update::UpdateNewEphemeralMessage(Box::new(types::UpdateNewEphemeralMessage { message }));
        Ok(updates_of(vec![update], peers).to_bytes())
    }

    /// `send_paid_media`: `sendPaidMedia`, with one shared caption and the payload. Only photos, videos and live
    /// photos, 1 to 10 of them, which the friendly method checks before coming here.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_paid_media(
        &self,
        client: &Client,
        chat: &PeerRef,
        star_count: i64,
        media: Vec<InputMedia<'_>>,
        payload: Option<String>,
        caption: Text,
        parse_mode: Option<ParseMode>,
        options: SendOptions,
    ) -> Result<Message> {
        let chat_id = match chat {
            PeerRef::Id(id) => *id,
            other => client.resolve(other).await?.0,
        };
        let me = self.me();
        let mut body = self.friendly_send_fields(client, chat_id, &options).await?;
        body.insert("star_count".into(), star_count.into());
        if let Some(payload) = payload.filter(|payload| !payload.is_empty()) {
            body.insert("payload".into(), payload.into());
        }
        let (text, entities) = client.write_text(caption, parse_mode).await?;
        if !text.is_empty() {
            put_text(&mut body, ("caption", "caption_entities"), &text, Some(entities.as_slice()), me);
        }
        flag(&mut body, "show_caption_above_media", options.invert_media);
        let mut files = Files::default();
        let mut items = Vec::with_capacity(media.len());
        for item in media {
            items.push(paid_item(&mut files, item).await?);
        }
        body.insert("media".into(), Value::Array(items));
        let sent: Value = self.api.call_with_files("sendPaidMedia", Value::Object(body), files.0).await?;
        let updates = base::Updates::Updates(Box::new(self.updates(vec![sent], false)?));
        Message::from_updates(client, updates, Message::request(chat_id, String::new(), None))
    }
}

/// A chosen link preview, a disabled one or both, as the Bot API's `link_preview_options`; `None` when neither is
/// set, which leaves the first link in the text previewed as usual.
pub(super) fn link_preview_json(
    page: Option<&types::InputMediaWebPage>,
    no_webpage: bool,
    show_above_text: bool,
) -> Option<Value> {
    let mut preview = Map::new();
    if no_webpage {
        preview.insert("is_disabled".into(), true.into());
    }
    if let Some(page) = page {
        preview.insert("url".into(), page.url.clone().into());
        preview.insert("prefer_large_media".into(), page.force_large_media.into());
        preview.insert("prefer_small_media".into(), page.force_small_media.into());
    }
    if show_above_text {
        preview.insert("show_above_text".into(), true.into());
    }
    (!preview.is_empty()).then(|| Value::Object(preview))
}

/// One item of paid media as the Bot API's `InputPaidMedia`: the still of a live photo under `photo` and its video
/// under `media`, the other kinds under `media`.
async fn paid_item(files: &mut Files, media: InputMedia<'_>) -> Result<Value> {
    let mut out = Map::new();
    let kind = match media.kind {
        MediaKind::Photo => "photo",
        MediaKind::Video => "video",
        MediaKind::LivePhoto => "live_photo",
        _ => return Err(Error::InvalidArgument("paid media takes only photos, videos and live photos")),
    };
    out.insert("type".into(), kind.into());
    if media.kind == MediaKind::LivePhoto {
        out.insert("photo".into(), files.add(&media.file, media.file_name.as_deref()).await?);
        let video = media.video.as_ref().ok_or(Error::InvalidArgument("a live photo needs its video"))?;
        out.insert("media".into(), files.add(video, None).await?);
    } else {
        out.insert("media".into(), files.add(&media.file, media.file_name.as_deref()).await?);
    }
    if media.kind == MediaKind::Video {
        if let Some(thumb) = media.thumb {
            out.insert("thumbnail".into(), files.add(&FileSource::from(thumb), None).await?);
        }
        if let Some(cover) = &media.cover {
            out.insert("cover".into(), files.add(cover, None).await?);
        }
        if let Some(start) = media.start_timestamp {
            out.insert("start_timestamp".into(), start.into());
        }
        for (key, value) in [("width", media.width), ("height", media.height), ("duration", media.duration)] {
            if value > 0 {
                out.insert(key.into(), value.into());
            }
        }
        flag(&mut out, "supports_streaming", media.supports_streaming);
    }
    Ok(Value::Object(out))
}

/// A widget's caption, from the text of the request, and whether it shows above the widget.
fn widget_caption(body: &mut Map<String, Value>, r: &f::messages::SendMedia, me: i64) {
    if !r.message.is_empty() {
        put_text(body, ("caption", "caption_entities"), &r.message, r.entities.as_deref(), me);
    }
    flag(body, "show_caption_above_media", r.invert_media);
}

/// A poll's question, options and settings, as `sendPoll` takes them.
fn poll(body: &mut Map<String, Value>, m: &types::InputMediaPoll, me: i64) -> Result<()> {
    let base::Poll::Poll(p) = &m.poll;
    let (question, entities) = text(&p.question, me);
    body.insert("question".into(), question);
    if let Some(entities) = entities {
        body.insert("question_entities".into(), entities);
    }
    let options = p.answers.iter().map(|answer| poll_option(answer, me)).collect::<Result<Vec<_>>>()?;
    body.insert("options".into(), Value::Array(options));
    // The Bot API makes a poll anonymous and lets voters change their vote unless told otherwise.
    body.insert("is_anonymous".into(), (!p.public_voters).into());
    body.insert("type".into(), if p.quiz { "quiz" } else { "regular" }.into());
    body.insert("allows_revoting".into(), (!p.revoting_disabled).into());
    flag(body, "allows_multiple_answers", p.multiple_choice);
    flag(body, "shuffle_options", p.shuffle_answers);
    flag(body, "allow_adding_options", p.open_answers);
    flag(body, "hide_results_until_closes", p.hide_results_until_close);
    flag(body, "members_only", p.subscribers_only);
    flag(body, "is_closed", p.closed);
    if let Some(codes) = &p.countries_iso2 {
        body.insert("country_codes".into(), codes.clone().into());
    }
    if let Some(period) = p.close_period {
        body.insert("open_period".into(), period.into());
    }
    if let Some(date) = p.close_date {
        body.insert("close_date".into(), date.into());
    }
    if let Some(ids) = &m.correct_answers {
        body.insert("correct_option_ids".into(), ids.clone().into());
    }
    if let Some(solution) = &m.solution {
        let entities = m.solution_entities.as_deref();
        put_text(body, ("explanation", "explanation_entities"), solution, entities, me);
    }
    if let Some(media) = &m.attached_media {
        body.insert("media".into(), poll_media(media)?);
    }
    if let Some(media) = &m.solution_media {
        body.insert("explanation_media".into(), poll_media(media)?);
    }
    Ok(())
}

fn poll_option(answer: &base::PollAnswer, me: i64) -> Result<Value> {
    let (option, media) = match answer {
        base::PollAnswer::InputPollAnswer(a) => (&a.text, a.media.as_ref()),
        base::PollAnswer::PollAnswer(a) => (&a.text, None),
    };
    let mut out = Map::new();
    let (option, entities) = text(option, me);
    out.insert("text".into(), option);
    if let Some(entities) = entities {
        out.insert("text_entities".into(), entities);
    }
    if let Some(media) = media {
        out.insert("media".into(), poll_media(media)?);
    }
    Ok(Value::Object(out))
}

/// Media of a poll's description, explanation or option: a place, or a link for an option. A file would have to be
/// uploaded over MTProto first, which a client in Bot API mode can't do.
fn poll_media(media: &base::InputMedia) -> Result<Value> {
    let mut out = Map::new();
    match media {
        base::InputMedia::InputMediaGeoPoint(m) => {
            out.insert("type".into(), "location".into());
            place(&mut out, &m.geo_point)?;
        }
        base::InputMedia::InputMediaVenue(m) => {
            out.insert("type".into(), "venue".into());
            venue(&mut out, m)?;
        }
        base::InputMedia::InputMediaWebPage(page) => {
            out.insert("type".into(), "link".into());
            out.insert("url".into(), page.url.clone().into());
        }
        _ => return Err(unsupported("files in polls")),
    }
    Ok(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::bot_api::bridge::Unsupported;
    use crate::bot_api::test_api::{TestApi, ok};
    use crate::raw::Deserializable;
    use crate::utils::get_channel_id;

    fn ephemeral(peer: Option<base::InputPeer>, receiver_id: base::InputUser) -> f::ephemeral::SendMessage {
        f::ephemeral::SendMessage {
            invert_media: false,
            welcome: false,
            anchor: true,
            noforwards: false,
            transcribed: false,
            peer,
            receiver_id,
            query_id: Some(1),
            message: "hi".into(),
            transcription_timestamps: None,
            entities: None,
            media: None,
            reply_markup: None,
            rich_message: None,
            random_id: 0,
            reply_to: None,
        }
    }

    /// The Bot API's answer to an ephemeral send in the supergroup 42, without who received it.
    fn ephemeral_answer() -> Value {
        let chat = json!({ "id": get_channel_id(42), "type": "supergroup", "title": "Guests" });
        json!({ "message_id": 0, "ephemeral_message_id": 31, "date": 1, "chat": chat, "text": "hi" })
    }

    fn sent_ephemeral(answer: &[u8]) -> types::EphemeralMessage {
        let base::Updates::Updates(updates) = base::Updates::from_bytes(answer).unwrap() else { panic!("no updates") };
        let Some(base::Update::UpdateNewEphemeralMessage(update)) = updates.updates.into_iter().next() else {
            panic!("no ephemeral message")
        };
        let base::EphemeralMessage::EphemeralMessage(message) = update.message;
        *message
    }

    #[tokio::test]
    async fn an_ephemeral_answer_to_an_inline_press_names_no_chat_or_receiver() {
        let mut known = ephemeral_answer();
        known["receiver_user"] = json!({ "id": 7, "is_bot": false, "first_name": "Ann" });
        let mut api = TestApi::start(vec![ok(known), ok(ephemeral_answer())]).await;
        let transport = api.transport();
        // The Bot API may leave the receiver out of its answer.
        for receiver in [7, 0] {
            let request = ephemeral(None, base::InputUser::InputUserEmpty);
            let sent = sent_ephemeral(&transport.send_ephemeral(request, None).await.unwrap());
            let parameters = json!({ "callback_query_id": "1", "replace_callback_query_message": true });
            let body = json!({ "text": "hi", "ephemeral_message_parameters": parameters });
            assert_eq!(api.call().await, ("sendMessage".to_owned(), body));
            assert_eq!((sent.peer_id, sent.receiver_id), (Some(get_peer(get_channel_id(42))), receiver));
        }
        // With no press to answer, nobody would receive it.
        let nobody = f::ephemeral::SendMessage { query_id: None, ..ephemeral(None, base::InputUser::InputUserEmpty) };
        let error = transport.send_ephemeral(nobody, None).await.unwrap_err();
        assert!(matches!(error, Error::InvalidArgument("no such user")), "{error:?}");
    }

    #[tokio::test]
    async fn an_ephemeral_answer_without_a_chat_names_no_receiver() {
        let mut api = TestApi::start(vec![ok(ephemeral_answer())]).await;
        let user = base::InputUser::InputUser(Box::new(types::InputUser { user_id: 7, access_hash: 0 }));
        let request = f::ephemeral::SendMessage { anchor: false, ..ephemeral(None, user) };
        let sent = sent_ephemeral(&api.transport().send_ephemeral(request, None).await.unwrap());
        let parameters = json!({ "callback_query_id": "1" });
        let body = json!({ "text": "hi", "ephemeral_message_parameters": parameters });
        assert_eq!(api.call().await, ("sendMessage".to_owned(), body));
        assert_eq!((sent.id, sent.receiver_id), (31, 7));
    }

    #[tokio::test]
    async fn a_sent_ephemeral_message_has_its_ephemeral_id() {
        let mut api = TestApi::start(vec![ok(ephemeral_answer())]).await;
        let channel = types::InputPeerChannel { channel_id: 42, access_hash: 0 };
        let user = types::InputUser { user_id: 7, access_hash: 0 };
        let request = ephemeral(
            Some(base::InputPeer::InputPeerChannel(Box::new(channel))),
            base::InputUser::InputUser(Box::new(user)),
        );
        let sent = sent_ephemeral(&api.transport().send_ephemeral(request, None).await.unwrap());
        assert_eq!((sent.id, sent.receiver_id), (31, 7));
        let body = api.call().await.1;
        assert_eq!(body["chat_id"], json!(get_channel_id(42)));
        assert_eq!(body["ephemeral_message_parameters"]["receiver_user_id"], json!(7));
    }

    fn text(text: &str) -> base::TextWithEntities {
        let text = types::TextWithEntities { text: text.into(), entities: Vec::new() };
        base::TextWithEntities::TextWithEntities(Box::new(text))
    }

    #[test]
    fn a_quiz_keeps_its_settings_and_explanation() {
        let answer = |t: &str| {
            base::PollAnswer::InputPollAnswer(Box::new(types::InputPollAnswer { text: text(t), media: None }))
        };
        let poll = types::Poll {
            id: 0,
            closed: false,
            public_voters: true,
            multiple_choice: false,
            quiz: true,
            open_answers: false,
            revoting_disabled: true,
            shuffle_answers: true,
            hide_results_until_close: false,
            creator: false,
            subscribers_only: false,
            question: text("2 + 2?"),
            answers: vec![answer("3"), answer("4")],
            close_period: Some(30),
            close_date: None,
            countries_iso2: None,
            hash: 0,
        };
        let media = types::InputMediaPoll {
            poll: base::Poll::Poll(Box::new(poll)),
            correct_answers: Some(vec![1]),
            attached_media: None,
            solution: Some("Math".into()),
            solution_entities: Some(Vec::new()),
            solution_media: None,
        };
        let mut body = Map::new();
        super::poll(&mut body, &media, 9).unwrap();
        let expected = json!({
            "question": "2 + 2?",
            "options": [{ "text": "3" }, { "text": "4" }],
            "is_anonymous": false,
            "type": "quiz",
            "allows_revoting": false,
            "shuffle_options": true,
            "open_period": 30,
            "correct_option_ids": [1],
            "explanation": "Math",
        });
        assert_eq!(Value::Object(body), expected);
    }

    #[test]
    fn poll_media_takes_places_and_a_link() {
        let page = types::InputMediaWebPage {
            force_large_media: false,
            force_small_media: false,
            optional: false,
            url: "https://example.com".into(),
        };
        let link = base::InputMedia::InputMediaWebPage(Box::new(page));
        assert_eq!(poll_media(&link).unwrap(), json!({ "type": "link", "url": "https://example.com" }));
        let dice = base::InputMedia::InputMediaDice(Box::new(types::InputMediaDice { emoticon: "🎲".into() }));
        let what = |media: &base::InputMedia| {
            poll_media(media).unwrap_err().downcast_ref::<Unsupported>().map(Unsupported::what)
        };
        assert_eq!(what(&dice), Some("files in polls"));
    }
}
