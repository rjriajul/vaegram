#![cfg(feature = "unstable-raw")]
//! How raw TL messages become friendly `Message` values: media variants, documents told apart by their
//! attributes, photos and their sizes, captions, replies and forum topics, forwards, service actions, and the file
//! ids each media carries.
//!
//! Every test goes through `Message::from_updates`, the public way to turn the TL updates Telegram sends into a
//! `Message`, so it reads what a handler reads. Nothing connects to Telegram.

use vaegram::Client;
use vaegram::enums::{
    ChatType, FileType, MaskPointType, MediaKind, PhoneCallDiscardReason, PollType, StickerFormat, StickerType,
};
use vaegram::raw::{base, types};
use vaegram::test::TestUser;
use vaegram::types::{FileLocation, FileSource, Media, Message, MessageOrigin, ServiceAction, Sticker};
use vaegram::utils::{get_channel_id, get_peer, get_peer_id};

/// The data center every test file claims.
const DC: i32 = 2;
/// The date on the messages and media built here.
const DATE: i32 = 1_700_000_000;

fn updates(raw: base::Message, chats: Vec<base::Chat>) -> base::Updates {
    let update =
        base::Update::UpdateNewMessage(Box::new(types::UpdateNewMessage { message: raw, pts: 1, pts_count: 1 }));
    let updates = types::Updates { updates: vec![update], users: Vec::new(), chats, date: DATE, seq: 0 };
    base::Updates::Updates(Box::new(updates))
}

/// The friendly message `raw` becomes, or `None` when vaegram drops it; `sent` is unused for the update forms here.
fn parse_in(client: &Client, raw: base::Message, chats: Vec<base::Chat>) -> Option<Message> {
    let sent = types::Message::new(0, get_peer(1), 0, String::new());
    Message::from_updates(client, updates(raw, chats), sent).ok()
}

fn plain(raw: types::Message) -> base::Message {
    base::Message::Message(Box::new(raw))
}

fn service(raw: types::MessageService) -> base::Message {
    base::Message::MessageService(Box::new(raw))
}

fn parse(raw: base::Message) -> Message {
    parse_in(&Client::offline(), raw, Vec::new()).expect("the message should have been delivered")
}

fn message(id: i32, peer: base::Peer, text: &str) -> types::Message {
    types::Message::new(id, peer, DATE, text.into())
}

fn media_message(id: i32, peer: base::Peer, media: base::MessageMedia, text: &str) -> base::Message {
    plain(types::Message { media: Some(media), ..message(id, peer, text) })
}

fn photo_message(id: i32, peer: base::Peer, text: &str, photo: base::Photo) -> types::Message {
    types::Message { media: Some(photo_media(photo)), ..message(id, peer, text) }
}

fn size(letter: &str, w: i32, h: i32, bytes: i32) -> base::PhotoSize {
    base::PhotoSize::PhotoSize(Box::new(types::PhotoSize { r#type: letter.into(), w, h, size: bytes }))
}

/// A photo with id 7, access hash 8 and the file reference `[9]`.
fn photo(sizes: Vec<base::PhotoSize>) -> base::Photo {
    base::Photo::Photo(Box::new(types::Photo::new(7, 8, vec![9], DATE, sizes, DC)))
}

fn photo_media(photo: base::Photo) -> base::MessageMedia {
    let media = types::MessageMediaPhoto { photo: Some(photo), ..Default::default() };
    base::MessageMedia::MessageMediaPhoto(Box::new(media))
}

/// A document with access hash 2, file reference `[3]` and 500 bytes.
fn document(id: i64, mime_type: &str, attributes: Vec<base::DocumentAttribute>) -> base::Document {
    base::Document::Document(Box::new(types::Document::new(
        id,
        2,
        vec![3],
        DATE,
        mime_type.into(),
        500,
        DC,
        attributes,
    )))
}

fn document_media(document: base::Document, video: bool, round: bool, voice: bool) -> base::MessageMedia {
    let media = types::MessageMediaDocument { video, round, voice, document: Some(document), ..Default::default() };
    base::MessageMedia::MessageMediaDocument(Box::new(media))
}

fn video_attribute(round_message: bool) -> base::DocumentAttribute {
    let video = types::DocumentAttributeVideo {
        round_message,
        supports_streaming: true,
        ..types::DocumentAttributeVideo::new(7.9, 640, 480)
    };
    base::DocumentAttribute::DocumentAttributeVideo(Box::new(video))
}

fn audio_attribute(voice: bool) -> base::DocumentAttribute {
    let audio = types::DocumentAttributeAudio {
        voice,
        title: (!voice).then(|| "Song".to_owned()),
        performer: (!voice).then(|| "Ann".to_owned()),
        waveform: voice.then(|| vec![1, 2, 3]),
        ..types::DocumentAttributeAudio::new(3)
    };
    base::DocumentAttribute::DocumentAttributeAudio(Box::new(audio))
}

fn sticker_attribute() -> base::DocumentAttribute {
    let sticker = types::DocumentAttributeSticker::new("🙂".into(), base::InputStickerSet::InputStickerSetEmpty);
    base::DocumentAttribute::DocumentAttributeSticker(Box::new(sticker))
}

fn image_size(w: i32, h: i32) -> base::DocumentAttribute {
    base::DocumentAttribute::DocumentAttributeImageSize(types::DocumentAttributeImageSize { w, h })
}

/// The chat entity Telegram sends for a supergroup (`megagroup`) or a broadcast channel.
fn channel(id: i64, megagroup: bool) -> base::Chat {
    let channel = types::Channel {
        megagroup,
        access_hash: Some(1),
        ..types::Channel::new(id, "Test channel".into(), base::ChatPhoto::ChatPhotoEmpty, DATE)
    };
    base::Chat::Channel(Box::new(channel))
}

fn file_id_of(media: &Media) -> &str {
    match media {
        Media::Photo(m) => &m.file_id,
        Media::Video(m) => &m.file_id,
        Media::Animation(m) => &m.file_id,
        Media::Voice(m) => &m.file_id,
        Media::Audio(m) => &m.file_id,
        Media::VideoNote(m) => &m.file_id,
        Media::Sticker(m) => &m.file_id,
        Media::Document(m) => &m.file_id,
        other => panic!("unexpected media: {other:?}"),
    }
}

#[test]
fn a_photo_is_its_largest_size_and_the_others_are_thumbs() {
    let sizes = vec![
        base::PhotoSize::PhotoSizeEmpty(Box::new(types::PhotoSizeEmpty { r#type: "s".into() })),
        size("m", 320, 213, 9_000),
        base::PhotoSize::PhotoSizeProgressive(Box::new(types::PhotoSizeProgressive {
            r#type: "y".into(),
            w: 1080,
            h: 1920,
            sizes: vec![1_000, 90_000],
        })),
        base::PhotoSize::PhotoStrippedSize(Box::new(types::PhotoStrippedSize {
            r#type: "i".into(),
            bytes: vec![1, 2, 3],
        })),
    ];
    let message = parse(media_message(1, get_peer(42), photo_media(photo(sizes)), ""));
    let photo = message.photo().expect("a photo");
    assert_eq!((photo.id, photo.width, photo.height), (7, 1080, 1920));
    assert_eq!((photo.file_size, photo.date), (90_000, DATE));
    let thumbs: Vec<_> = photo.thumbs.iter().map(|t| (t.width, t.height, t.file_size)).collect();
    assert_eq!(thumbs, [(320, 213, 9_000)], "an empty, stripped or full size is not a thumb");
    assert_ne!(photo.file_unique_id, photo.thumbs[0].file_unique_id);
    assert_eq!((message.text(), message.caption()), ("", None));
}

#[test]
fn a_photo_without_sizes_has_no_media_but_keeps_its_caption() {
    let message = parse(media_message(1, get_peer(42), photo_media(photo(Vec::new())), "look"));
    assert!(message.media.is_none());
    assert_eq!(message.text(), "");
    assert_eq!(message.caption(), Some("look"));
}

#[test]
fn a_photo_with_only_a_stripped_size_has_no_media() {
    let stripped = base::PhotoSize::PhotoStrippedSize(Box::new(types::PhotoStrippedSize {
        r#type: "i".into(),
        bytes: vec![1, 2],
    }));
    let message = parse(media_message(1, get_peer(42), photo_media(photo(vec![stripped])), ""));
    assert!(message.media.is_none());
}

#[test]
fn a_photo_in_a_private_chat_names_the_user_as_chat_and_sender() {
    let message = parse(media_message(5, get_peer(42), photo_media(photo(vec![size("x", 800, 600, 1_000)])), "hi"));
    assert_eq!((message.id, message.chat.id), (5, 42));
    assert_eq!(message.chat.kind, ChatType::Private);
    assert_eq!(message.from_user.as_ref().map(|u| u.id), Some(42));
    assert_eq!((message.text(), message.caption()), ("", Some("hi")));
}

#[test]
fn a_channel_post_uses_the_minus_100_id_and_has_no_sender_user() {
    let mut raw = photo_message(6, get_peer(get_channel_id(5)), "post", photo(vec![size("x", 800, 600, 9)]));
    raw.post = true;
    let message = parse_in(&Client::offline(), plain(raw), vec![channel(5, false)]).expect("a channel post");
    assert_eq!((message.chat.id, message.chat.kind), (get_channel_id(5), ChatType::Channel));
    assert!(message.from_user.is_none());
    assert_eq!(message.sender_chat.as_ref().map(|c| c.id), Some(get_channel_id(5)));
    assert!(message.channel_post);
}

#[tokio::test]
async fn an_unmapped_media_constructor_is_unknown_and_not_dropped() {
    let message = parse(media_message(1, get_peer(42), base::MessageMedia::MessageMediaUnsupported, "hi"));
    let media = message.media.as_ref().expect("kept as unknown media");
    assert!(matches!(media, Media::Unknown { constructor_id: 0x9f84_f49e, .. }));
    assert_eq!(media.kind(), MediaKind::Unknown);
    // Nothing to download: the request fails before anything is sent.
    let error = message.download().await.expect_err("no file to download");
    assert!(matches!(error, vaegram::Error::InvalidArgument(_)), "{error:?}");
}

#[test]
fn documents_are_told_apart_by_their_attributes() {
    let video = parse(media_message(
        1,
        get_peer(42),
        document_media(document(1, "video/mp4", vec![video_attribute(false)]), false, false, false),
        "",
    ));
    let video = video.video().expect("a video");
    assert_eq!((video.width, video.height, video.duration), (640, 480, 7), "7.9 seconds are cut to 7");
    assert!(video.supports_streaming);
    assert_eq!(video.file_size, 500);

    // A GIF carries a video attribute too; the animated attribute wins.
    let animated = vec![video_attribute(false), base::DocumentAttribute::DocumentAttributeAnimated];
    let gif = parse(media_message(
        1,
        get_peer(42),
        document_media(document(2, "video/mp4", animated), false, false, false),
        "",
    ));
    let gif = gif.animation().expect("an animation");
    assert_eq!((gif.width, gif.height, gif.duration), (640, 480, 7));

    // The message's own video flag marks a video even without a video attribute.
    let flagged = parse(media_message(
        1,
        get_peer(42),
        document_media(document(3, "video/mp4", Vec::new()), true, false, false),
        "",
    ));
    let flagged = flagged.video().expect("a video");
    assert_eq!((flagged.width, flagged.height, flagged.duration), (0, 0, 0));

    // Round beats the video attribute.
    let round = parse(media_message(
        1,
        get_peer(42),
        document_media(document(4, "video/mp4", vec![video_attribute(true)]), false, false, false),
        "",
    ));
    let round = round.video_note().expect("a round video");
    assert_eq!((round.length, round.duration), (640, 7));

    let song = parse(media_message(
        1,
        get_peer(42),
        document_media(document(5, "audio/mpeg", vec![audio_attribute(false)]), false, false, false),
        "",
    ));
    let song = song.audio().expect("an audio file");
    assert_eq!((song.duration, song.title.as_deref(), song.performer.as_deref()), (3, Some("Song"), Some("Ann")));

    let voice = parse(media_message(
        1,
        get_peer(42),
        document_media(document(6, "audio/ogg", vec![audio_attribute(true)]), false, false, false),
        "",
    ));
    let voice = voice.voice().expect("a voice note");
    assert_eq!((voice.duration, voice.waveform.clone()), (3, Some(vec![1, 2, 3])));
}

#[test]
fn a_voice_or_round_flag_works_without_its_attribute() {
    let voice = parse(media_message(
        1,
        get_peer(42),
        document_media(document(1, "audio/ogg", Vec::new()), false, false, true),
        "",
    ));
    let voice = voice.voice().expect("a voice note");
    assert_eq!((voice.duration, voice.waveform.clone()), (0, None));

    let round = parse(media_message(
        1,
        get_peer(42),
        document_media(document(2, "video/mp4", Vec::new()), false, true, false),
        "",
    ));
    let round = round.video_note().expect("a round video");
    assert_eq!((round.length, round.duration), (0, 0));
}

#[test]
fn a_sticker_needs_a_sticker_attribute() {
    let plain_file = parse(media_message(
        1,
        get_peer(42),
        document_media(document(1, "image/webp", vec![image_size(512, 512)]), false, false, false),
        "",
    ));
    assert!(plain_file.sticker().is_none() && plain_file.document().is_some());

    let sticker = parse(media_message(
        2,
        get_peer(42),
        document_media(document(2, "image/webp", vec![sticker_attribute(), image_size(512, 480)]), false, false, false),
        "",
    ));
    let sticker = sticker.sticker().expect("a sticker");
    assert_eq!((sticker.kind, sticker.width, sticker.height), (StickerType::Regular, 512, 480));
    assert_eq!(sticker.emoji.as_deref(), Some("🙂"));
    assert!(!sticker.is_animated && !sticker.is_video && !sticker.is_premium);
    assert_eq!((sticker.custom_emoji_id, sticker.mask_position), (None, None));
}

#[test]
fn a_custom_emoji_is_a_sticker_named_by_its_document_id() {
    // Custom emoji come from `messages.getCustomEmojiDocuments`, not as message media, so read the document itself.
    let custom = types::DocumentAttributeCustomEmoji {
        free: false,
        text_color: true,
        ..types::DocumentAttributeCustomEmoji::new("⭐".into(), base::InputStickerSet::InputStickerSetEmpty)
    };
    let attributes =
        vec![base::DocumentAttribute::DocumentAttributeCustomEmoji(Box::new(custom)), image_size(100, 100)];
    let sticker = Sticker::parse(&document(9, "application/x-tgsticker", attributes)).expect("a custom emoji");
    assert_eq!((sticker.kind, sticker.custom_emoji_id), (StickerType::CustomEmoji, Some(9)));
    assert_eq!(sticker.emoji.as_deref(), Some("⭐"));
    assert!(sticker.is_animated && sticker.needs_repainting && sticker.is_premium);
    assert!(sticker.mask_position.is_none());
}

#[test]
fn a_mask_sticker_carries_its_face_position() {
    let coords = types::MaskCoords { n: 2, x: 0.5, y: -0.25, zoom: 1.5 };
    let mask = types::DocumentAttributeSticker {
        mask: true,
        mask_coords: Some(base::MaskCoords::MaskCoords(Box::new(coords))),
        ..types::DocumentAttributeSticker::new(String::new(), base::InputStickerSet::InputStickerSetEmpty)
    };
    let attributes = vec![base::DocumentAttribute::DocumentAttributeSticker(Box::new(mask)), image_size(512, 512)];
    let sticker = Sticker::parse(&document(31, "image/webp", attributes)).expect("a mask");
    assert_eq!((sticker.kind, sticker.width, sticker.height), (StickerType::Mask, 512, 512));
    assert_eq!(sticker.emoji, None, "a mask stands for no emoji");
    let position = sticker.mask_position.expect("a face position");
    assert_eq!(
        (position.point, position.x_shift, position.y_shift, position.scale),
        (MaskPointType::Mouth, 0.5, -0.25, 1.5)
    );
    assert_eq!(sticker.format(), StickerFormat::Static);
}

fn text_with_entities(text: &str) -> base::TextWithEntities {
    let text = types::TextWithEntities { text: text.into(), entities: Vec::new() };
    base::TextWithEntities::TextWithEntities(Box::new(text))
}

fn poll_answer(option: &[u8], text: &str) -> base::PollAnswer {
    let answer = types::PollAnswer::new(text_with_entities(text), option.to_vec());
    base::PollAnswer::PollAnswer(Box::new(answer))
}

#[test]
fn a_quiz_reports_its_options_votes_and_right_answers() {
    let poll = types::Poll {
        closed: true,
        quiz: true,
        close_period: Some(600),
        close_date: Some(1_800_000_000),
        ..types::Poll::new(4, text_with_entities("Q?"), vec![poll_answer(b"A", "Yes"), poll_answer(b"B", "No")], 0)
    };
    let voters = |option: &[u8], count: i32, correct: bool| {
        let voters = types::PollAnswerVoters {
            chosen: false,
            correct,
            option: option.to_vec(),
            voters: Some(count),
            recent_voters: None,
        };
        base::PollAnswerVoters::PollAnswerVoters(Box::new(voters))
    };
    let results = types::PollResults {
        results: Some(vec![voters(b"A", 3, false), voters(b"B", 2, true)]),
        total_voters: Some(9),
        solution: Some("Because".into()),
        ..Default::default()
    };
    let media = types::MessageMediaPoll::new(
        base::Poll::Poll(Box::new(poll)),
        base::PollResults::PollResults(Box::new(results)),
    );
    let message = parse(media_message(1, get_peer(42), base::MessageMedia::MessageMediaPoll(Box::new(media)), ""));
    let poll = message.poll().expect("a poll");
    assert_eq!((poll.id, poll.question.as_str()), (4, "Q?"));
    let options: Vec<_> = poll.options.iter().map(|o| (o.text.as_str(), o.voter_count)).collect();
    assert_eq!(options, [("Yes", 3), ("No", 2)]);
    assert_eq!(poll.total_voter_count, 9);
    assert_eq!((poll.kind, poll.is_anonymous, poll.is_closed), (PollType::Quiz, true, true));
    assert!(!poll.allows_multiple_answers);
    assert_eq!(poll.correct_option_ids, vec![1]);
    assert_eq!(poll.correct_option_id, Some(1));
    assert_eq!(poll.explanation.as_deref(), Some("Because"));
    assert_eq!((poll.open_period, poll.close_date), (Some(600), Some(1_800_000_000)));
}

#[test]
fn a_poll_without_results_counts_nothing() {
    let poll = types::Poll::new(7, text_with_entities("Pick"), vec![poll_answer(b"x", "X")], 0);
    let media =
        types::MessageMediaPoll::new(base::Poll::Poll(Box::new(poll)), base::PollResults::PollResults(Box::default()));
    let message = parse(media_message(1, get_peer(42), base::MessageMedia::MessageMediaPoll(Box::new(media)), ""));
    let poll = message.poll().expect("a poll");
    assert_eq!((poll.kind, poll.total_voter_count, poll.options[0].voter_count), (PollType::Regular, 0, 0));
    assert!(poll.correct_option_ids.is_empty() && poll.correct_option_id.is_none());
    assert_eq!((poll.explanation.as_deref(), poll.open_period, poll.close_date), (None, None, None));
}

#[test]
fn a_quote_in_a_forum_topic_keeps_both_ids_and_the_quote() {
    let header = types::MessageReplyHeader {
        forum_topic: true,
        quote: true,
        reply_to_msg_id: Some(12),
        reply_to_top_id: Some(10),
        quote_text: Some("hi".into()),
        quote_offset: Some(3),
        ..Default::default()
    };
    let raw = types::Message {
        reply_to: Some(base::MessageReplyHeader::MessageReplyHeader(Box::new(header))),
        ..message(13, get_peer(get_channel_id(5)), "reply")
    };
    let message = parse_in(&Client::offline(), plain(raw), vec![channel(5, true)]).expect("a reply");
    assert_eq!((message.reply_to_message_id, message.message_thread_id), (Some(12), Some(10)));
    assert!(message.is_topic_message);
    let quote = message.quote.expect("the quote");
    assert_eq!((quote.text.as_str(), quote.position, quote.is_manual), ("hi", 3, true));
}

#[test]
fn a_header_that_only_names_the_topic_is_not_a_reply() {
    let header = types::MessageReplyHeader { forum_topic: true, reply_to_msg_id: Some(10), ..Default::default() };
    let raw = types::Message {
        reply_to: Some(base::MessageReplyHeader::MessageReplyHeader(Box::new(header))),
        ..message(11, get_peer(get_channel_id(5)), "in the topic")
    };
    let message = parse_in(&Client::offline(), plain(raw), vec![channel(5, true)]).expect("a topic message");
    assert_eq!((message.reply_to_message_id, message.message_thread_id), (None, Some(10)));
    assert!(message.is_topic_message);
}

#[test]
fn a_reply_to_a_story_names_the_story_and_its_chat() {
    let story = types::MessageReplyStoryHeader { peer: get_peer(get_channel_id(5)), story_id: 44 };
    let raw = types::Message {
        reply_to: Some(base::MessageReplyHeader::MessageReplyStoryHeader(Box::new(story))),
        ..message(1, get_peer(42), "story")
    };
    let message = parse(plain(raw));
    assert_eq!((message.reply_to_story_id, message.reply_to_story_user_id), (Some(44), Some(get_channel_id(5))));
    assert_eq!(message.reply_to_message_id, None);
}

#[test]
fn a_reply_in_another_chat_leaves_the_reply_id_empty() {
    let forwarded = types::MessageFwdHeader {
        from_id: Some(get_peer(get_channel_id(3))),
        channel_post: Some(77),
        ..types::MessageFwdHeader::new(DATE)
    };
    let header = types::MessageReplyHeader {
        reply_to_msg_id: Some(77),
        reply_to_peer_id: Some(get_peer(get_channel_id(3))),
        reply_from: Some(base::MessageFwdHeader::MessageFwdHeader(Box::new(forwarded))),
        ..Default::default()
    };
    let raw = types::Message {
        reply_to: Some(base::MessageReplyHeader::MessageReplyHeader(Box::new(header))),
        ..message(1, get_peer(42), "another chat")
    };
    let message = parse(plain(raw));
    assert_eq!(message.reply_to_message_id, None);
    let external = message.external_reply.expect("an external reply");
    assert_eq!((external.chat.as_ref().map(|c| c.id), external.message_id), (Some(get_channel_id(3)), Some(77)));
    assert!(matches!(&external.origin, MessageOrigin::Channel { message_id: 77, .. }));
}

#[test]
fn forwards_name_their_origin() {
    let origin = |header: types::MessageFwdHeader| {
        let raw = types::Message {
            fwd_from: Some(base::MessageFwdHeader::MessageFwdHeader(Box::new(header))),
            ..message(1, get_peer(42), "forward")
        };
        parse(plain(raw)).forward_origin.expect("a forward")
    };

    let user = origin(types::MessageFwdHeader { from_id: Some(get_peer(5)), ..types::MessageFwdHeader::new(DATE) });
    assert!(matches!(&*user, MessageOrigin::User { sender_user, .. } if sender_user.id == 5));

    let hidden =
        origin(types::MessageFwdHeader { from_name: Some("Hidden".into()), ..types::MessageFwdHeader::new(DATE) });
    assert!(
        matches!(&*hidden, MessageOrigin::HiddenUser { sender_user_name, .. } if sender_user_name.as_str() == "Hidden")
    );

    let channel_origin = origin(types::MessageFwdHeader {
        from_id: Some(get_peer(get_channel_id(9))),
        channel_post: Some(44),
        ..types::MessageFwdHeader::new(DATE)
    });
    assert!(matches!(
        &*channel_origin,
        MessageOrigin::Channel { chat, message_id: 44, .. } if chat.id == get_channel_id(9)
    ));

    // An imported export may name the sender only in the post author.
    let imported = origin(types::MessageFwdHeader {
        imported: true,
        post_author: Some("Bob".into()),
        ..types::MessageFwdHeader::new(DATE)
    });
    assert!(matches!(&*imported, MessageOrigin::Import { sender_user_name, .. } if sender_user_name.as_str() == "Bob"));
}

#[test]
fn an_album_edit_date_and_view_counts_are_kept() {
    let mut raw = message(3, get_peer(42), "photo");
    raw.grouped_id = Some(900);
    raw.edit_date = Some(DATE + 100);
    raw.views = Some(41);
    let parsed = parse(plain(raw));
    assert_eq!((parsed.media_group_id, parsed.edit_date), (Some(900), Some(DATE + 100)));
    assert_eq!((parsed.views, parsed.forwards), (Some(41), None), "forwards absent means None");

    let mut raw = message(4, get_peer(42), "post");
    raw.forwards = Some(7);
    assert_eq!(parse(plain(raw)).forwards, Some(7));
}

#[test]
fn an_empty_message_has_no_text_and_no_caption() {
    let message = parse(plain(message(1, get_peer(42), "")));
    assert_eq!((message.text(), message.caption()), ("", None));
    assert!(message.media.is_none());
    assert!(message.entities().is_none() && message.caption_entities().is_none());
    assert!(message.command().is_none());
}

#[test]
fn dates_at_the_i32_limit_are_kept_as_they_come() {
    let raw =
        types::Message { edit_date: Some(i32::MAX), ..types::Message::new(1, get_peer(42), i32::MAX, String::new()) };
    let message = parse(plain(raw));
    assert_eq!((message.date, message.edit_date), (i32::MAX, Some(i32::MAX)));
}

#[test]
fn a_pin_without_its_header_is_dropped_and_a_full_one_is_kept() {
    let bare =
        types::MessageService::new(9, get_peer(get_channel_id(5)), 1, base::MessageAction::MessageActionPinMessage);
    assert!(
        parse_in(&Client::offline(), service(bare), vec![channel(5, true)]).is_none(),
        "a pin that names no message is malformed"
    );

    let header = types::MessageReplyHeader { reply_to_msg_id: Some(12), ..Default::default() };
    let pinned = types::MessageService {
        reply_to: Some(base::MessageReplyHeader::MessageReplyHeader(Box::new(header))),
        ..types::MessageService::new(9, get_peer(get_channel_id(5)), 1, base::MessageAction::MessageActionPinMessage)
    };
    let message = parse_in(&Client::offline(), service(pinned), vec![channel(5, true)]).expect("a pin");
    assert_eq!(message.service, Some(ServiceAction::PinnedMessage(12)));
    assert_eq!(message.reply_to_message_id, None);
    assert!(!message.is_topic_message);
}

#[test]
fn a_topic_edit_reports_which_kind_it_is() {
    let edit = |title: Option<&str>, closed: Option<bool>, hidden: Option<bool>| {
        let edit = types::MessageActionTopicEdit { title: title.map(Into::into), icon_emoji_id: None, closed, hidden };
        base::MessageAction::MessageActionTopicEdit(Box::new(edit))
    };
    let topic_service = |action| service(types::MessageService::new(9, get_peer(get_channel_id(5)), 1, action));

    let closed = parse_in(&Client::offline(), topic_service(edit(None, Some(true), None)), vec![channel(5, true)]);
    assert_eq!(closed.expect("a service message").service, Some(ServiceAction::ForumTopicClosed));

    let renamed = parse_in(&Client::offline(), topic_service(edit(Some("New"), None, None)), vec![channel(5, true)]);
    let renamed = renamed.expect("a service message");
    assert!(matches!(renamed.service, Some(ServiceAction::ForumTopicEdited(e)) if e.title.as_deref() == Some("New")));

    let hidden = parse_in(&Client::offline(), topic_service(edit(None, None, Some(true))), Vec::new());
    assert_eq!(hidden.expect("a service message").service, Some(ServiceAction::GeneralForumTopicHidden));
}

#[test]
fn a_group_call_without_a_duration_is_still_going() {
    let call = base::InputGroupCall::InputGroupCall(Box::new(types::InputGroupCall { id: 1, access_hash: 2 }));
    let group_service = |action| service(types::MessageService::new(9, get_peer(-5), 1, action));

    let started = types::MessageActionGroupCall::new(call.clone());
    let started = parse_in(
        &Client::offline(),
        group_service(base::MessageAction::MessageActionGroupCall(Box::new(started))),
        Vec::new(),
    );
    assert_eq!(started.expect("a service message").service, Some(ServiceAction::VideoChatStarted));

    let ended = types::MessageActionGroupCall { duration: Some(60), ..types::MessageActionGroupCall::new(call) };
    let ended = parse_in(
        &Client::offline(),
        group_service(base::MessageAction::MessageActionGroupCall(Box::new(ended))),
        Vec::new(),
    );
    assert!(matches!(
        ended.expect("a service message").service,
        Some(ServiceAction::VideoChatEnded { duration: 60, .. })
    ));
}

#[test]
fn a_call_service_message_follows_its_reason() {
    let call = |reason: Option<base::PhoneCallDiscardReason>, duration: Option<i32>| {
        let call =
            types::MessageActionPhoneCall { video: true, reason, duration, ..types::MessageActionPhoneCall::new(7) };
        let message = service(types::MessageService::new(
            9,
            get_peer(42),
            1,
            base::MessageAction::MessageActionPhoneCall(Box::new(call)),
        ));
        parse_in(&Client::offline(), message, Vec::new()).expect("a service message").service
    };

    assert!(matches!(call(None, None), Some(ServiceAction::PhoneCallStarted { id: 7, is_video: true, .. })));

    let ended = call(Some(base::PhoneCallDiscardReason::PhoneCallDiscardReasonMissed), Some(5));
    let Some(ServiceAction::PhoneCallEnded(ended)) = ended else { panic!("not an ended call") };
    assert_eq!((ended.id, ended.is_video, ended.duration), (7, true, Some(5)));
    assert_eq!(ended.reason, PhoneCallDiscardReason::Missed);
}

#[test]
fn a_channel_creation_knows_whether_it_is_a_supergroup() {
    let created = |chats: Vec<base::Chat>| {
        let action = base::MessageAction::MessageActionChannelCreate(Box::new(types::MessageActionChannelCreate {
            title: "T".into(),
        }));
        let message = service(types::MessageService::new(9, get_peer(get_channel_id(5)), 1, action));
        parse_in(&Client::offline(), message, chats).expect("a service message").service
    };
    assert_eq!(created(vec![channel(5, false)]), Some(ServiceAction::ChannelChatCreated));
    assert_eq!(created(vec![channel(5, true)]), Some(ServiceAction::SupergroupChatCreated));
}

#[test]
fn chat_ids_round_trip_through_the_bot_api_form() {
    assert_eq!(get_channel_id(1234), -1_000_000_001_234);
    assert!(matches!(get_peer(42), base::Peer::PeerUser(_)));
    assert!(matches!(get_peer(-5), base::Peer::PeerChat(_)));
    assert!(matches!(get_peer(-1_000_000_000_000), base::Peer::PeerChannel(_)));
    for id in [1i64, 42, -1, -5, 0, -999_999_999_999, -1_000_000_000_000, -1_000_000_001_234, i64::MAX, i64::MIN] {
        assert_eq!(get_peer_id(&get_peer(id)), id, "{id} did not come back");
    }
}

#[test]
fn each_media_file_id_round_trips_its_kind_and_data_center() {
    let cases = [
        (photo_media(photo(vec![size("x", 800, 600, 1_000)])), FileType::Photo),
        (document_media(document(11, "video/mp4", vec![video_attribute(false)]), false, false, false), FileType::Video),
        (
            document_media(
                document(
                    12,
                    "video/mp4",
                    vec![video_attribute(false), base::DocumentAttribute::DocumentAttributeAnimated],
                ),
                false,
                false,
                false,
            ),
            FileType::Animation,
        ),
        (document_media(document(13, "audio/ogg", vec![audio_attribute(true)]), false, false, false), FileType::Voice),
        (
            document_media(document(14, "audio/mpeg", vec![audio_attribute(false)]), false, false, false),
            FileType::Audio,
        ),
        (document_media(document(15, "video/mp4", Vec::new()), false, true, false), FileType::VideoNote),
        (document_media(document(16, "image/webp", vec![sticker_attribute()]), false, false, false), FileType::Sticker),
        (document_media(document(17, "application/pdf", Vec::new()), false, false, false), FileType::Document),
    ];
    for (media, kind) in cases {
        let message = parse(media_message(1, get_peer(42), media, ""));
        let file_id = file_id_of(message.media.as_ref().expect("media"));
        assert_eq!(FileType::of(file_id).expect("a file id"), kind);
        assert_eq!(FileLocation::try_from(file_id).expect("a download location").dc_id, Some(DC));
    }
}

#[test]
fn a_photo_size_file_id_is_a_photo_and_a_document_thumbnail_only_downloads() {
    let message = parse(media_message(
        1,
        get_peer(42),
        photo_media(photo(vec![size("s", 90, 60, 1_000), size("x", 800, 600, 9_000)])),
        "",
    ));
    let photo = message.photo().expect("a photo");
    let thumb = &photo.thumbs[0];
    assert_eq!(FileType::of(&thumb.file_id).expect("a file id"), FileType::Photo);
    assert!(FileSource::file_id(&thumb.file_id).is_ok(), "a photo size can be sent again");
    assert_eq!(FileLocation::try_from(&thumb.file_id).expect("a location").dc_id, Some(DC));

    let thumbnail =
        base::PhotoSize::PhotoSize(Box::new(types::PhotoSize { r#type: "m".into(), w: 320, h: 180, size: 4_000 }));
    let base::Document::Document(mut file) = document(20, "application/pdf", Vec::new()) else { unreachable!() };
    file.thumbs = Some(vec![thumbnail]);
    let media = document_media(base::Document::Document(file), false, false, false);
    let message = parse(media_message(1, get_peer(42), media, ""));
    let file = message.document().expect("a document");
    let thumb = &file.thumbs[0];
    assert_eq!(FileType::of(&thumb.file_id).expect("a file id"), FileType::Thumbnail);
    assert!(matches!(FileSource::file_id(&thumb.file_id), Err(vaegram::Error::InvalidArgument(_))));
    assert_eq!(FileLocation::try_from(&thumb.file_id).expect("a location").dc_id, Some(DC));
    assert_ne!(thumb.file_id, file.file_id);
    assert_ne!(thumb.file_unique_id, file.file_unique_id);
    assert_eq!(FileType::of(&file.file_id).expect("a file id"), FileType::Document);
}

#[cfg(feature = "json")]
#[tokio::test]
async fn a_photo_file_id_sends_the_same_photo_back() {
    let (client, recorder) = Client::recording();
    recorder.know_user(TestUser::new(42));
    let raw = media_message(1, get_peer(42), photo_media(photo(vec![size("x", 800, 600, 9_000)])), "");
    let message = parse_in(&client, raw, Vec::new()).expect("a photo");
    let file_id = message.photo().expect("a photo").file_id.clone();

    let source = FileSource::file_id(&file_id).expect("a stored photo");
    client.send_photo(42, source).await.expect("a photo send");
    let call = recorder.calls().into_iter().find(|c| c.method == "messages.sendMedia").expect("a sendMedia call");
    let json: serde_json::Value = serde_json::from_str(&call.request_json()).expect("JSON");
    assert_eq!(json["media"]["_"], "inputMediaPhoto");
    assert_eq!(json["media"]["id"]["_"], "inputPhoto");
    assert_eq!(json["media"]["id"]["id"], 7);
    assert_eq!(json["media"]["id"]["access_hash"], 8);
    assert_eq!(json["media"]["id"]["file_reference"], "CQ");
}

#[cfg(feature = "json")]
#[tokio::test]
async fn a_document_file_id_sends_the_same_file_back() {
    let (client, recorder) = Client::recording();
    recorder.know_user(TestUser::new(42));
    let media = document_media(document(777, "video/mp4", vec![video_attribute(false)]), false, false, false);
    let message = parse_in(&client, media_message(1, get_peer(42), media, ""), Vec::new()).expect("a video");
    let file_id = message.video().expect("a video").file_id.clone();

    let source = FileSource::file_id(&file_id).expect("a stored document");
    client.send_document(42, source).await.expect("a document send");
    let call = recorder.calls().into_iter().find(|c| c.method == "messages.sendMedia").expect("a sendMedia call");
    let json: serde_json::Value = serde_json::from_str(&call.request_json()).expect("JSON");
    assert_eq!(json["media"]["_"], "inputMediaDocument");
    assert_eq!(json["media"]["id"]["_"], "inputDocument");
    assert_eq!(json["media"]["id"]["id"], 777);
    assert_eq!(json["media"]["id"]["access_hash"], 2);
    assert_eq!(json["media"]["id"]["file_reference"], "Aw");
}
