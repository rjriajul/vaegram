use crate::enums::{FileType, StickerFormat, StickerType};
use crate::raw::{base, types};
use crate::types::{Document, FileLocation, MaskPosition, StickerSetRef, Thumbnail};

use super::input_document;

/// A sticker, mask or custom emoji.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct Sticker {
    /// Identifier for downloading or reusing the file.
    pub file_id: String,
    /// Identifier that stays the same for the file over time and across clients. It can't be used to download.
    pub file_unique_id: String,
    /// Telegram's id of the underlying document.
    pub id: i64,
    /// Whether this is a regular sticker, a mask or a custom emoji.
    pub kind: StickerType,
    /// MIME type of the file, such as `image/webp`.
    pub mime_type: String,
    /// Size of the file in bytes.
    pub file_size: i64,
    /// Unix time when the file was uploaded.
    pub date: i32,
    /// Width in pixels. 0 if the file carries no size.
    pub width: i32,
    /// Height in pixels. 0 if the file carries no size.
    pub height: i32,
    /// `true` for animated (TGS) stickers.
    pub is_animated: bool,
    /// `true` for video (WEBM) stickers.
    pub is_video: bool,
    /// Emoji the sticker is associated with. `None` if the sticker has no emoji.
    pub emoji: Option<String>,
    /// Every emoji the sticker stands for. A sticker from its set's own listing
    /// ([`get_sticker_set`](crate::Client::get_sticker_set)) has all those its set tags it with; any other has
    /// just `emoji`, or none.
    pub emojis: Vec<String>,
    /// Where a mask sits on a face. `None` unless the sticker is a mask.
    pub mask_position: Option<MaskPosition>,
    /// Id to use in a custom emoji entity. `None` unless the sticker is a custom emoji.
    pub custom_emoji_id: Option<i64>,
    /// `true` if clients recolor the custom emoji to match the surrounding text.
    pub needs_repainting: bool,
    /// `true` for a premium sticker (one with a full-screen effect) or a custom emoji that isn't free.
    pub is_premium: bool,
    /// Smaller copies of the file's preview.
    pub thumbs: Vec<Thumbnail>,
    /// The short name of the set the sticker is from: filled when it comes from a set's own listing, or when the
    /// client's `fetch_stickers` option looked it up. `None` otherwise, and for stickers in no set.
    pub set_name: Option<String>,
    /// The display title of that set. Filled along with `set_name` when Telegram's answer brought the set.
    pub set_title: Option<String>,
    // The set the sticker names, as id and access hash, for looking its name up.
    pub(crate) set: Option<(i64, i64)>,
    pub(crate) location: FileLocation,
}

impl Sticker {
    /// Reads a sticker, mask or custom emoji from a raw document. `None` for any other file.
    ///
    /// Experimental (`unstable-raw`): may change or go away in any release.
    #[cfg(feature = "unstable-raw")]
    pub fn parse(document: &base::Document) -> Option<Sticker> {
        Sticker::parse_document(document)
    }

    #[cfg(not(feature = "unstable-raw"))]
    pub(crate) fn parse(document: &base::Document) -> Option<Sticker> {
        Sticker::parse_document(document)
    }

    fn parse_document(document: &base::Document) -> Option<Sticker> {
        let base::Document::Document(raw) = document else { return None };
        Sticker::from_document(Document::parse_as(document, FileType::Sticker)?, raw)
    }

    /// The set the sticker is from, to pass to [`get_sticker_set`](crate::Client::get_sticker_set) or
    /// [`StickerSource::from_set`](crate::types::StickerSource::from_set). `None` for a sticker in no set.
    pub fn set_ref(&self) -> Option<StickerSetRef> {
        self.set.map(|(id, access_hash)| StickerSetRef::from_id(id, access_hash))
    }

    /// Returns the file format, derived from `is_animated` and `is_video`.
    pub fn format(&self) -> StickerFormat {
        if self.is_animated {
            StickerFormat::Animated
        } else if self.is_video {
            StickerFormat::Video
        } else {
            StickerFormat::Static
        }
    }

    /// `None` when the attributes mark neither a sticker nor a custom emoji.
    pub(crate) fn from_document(document: Document, raw: &types::Document) -> Option<Sticker> {
        let (mut sticker, mut image, mut video, mut set) = (None, None, None, None);
        for attribute in &raw.attributes {
            match attribute {
                base::DocumentAttribute::DocumentAttributeSticker(a) => {
                    let kind = if a.mask { StickerType::Mask } else { StickerType::Regular };
                    // A premium sticker carries its full-screen effect as the "f" video thumbnail.
                    let premium = raw
                        .video_thumbs
                        .iter()
                        .flatten()
                        .any(|size| matches!(size, base::VideoSize::VideoSize(s) if s.r#type == "f"));
                    sticker =
                        Some((kind, &a.alt, a.mask_coords.as_ref().and_then(MaskPosition::parse), false, premium));
                    set = set_id(&a.stickerset);
                }
                base::DocumentAttribute::DocumentAttributeCustomEmoji(a) => {
                    sticker = Some((StickerType::CustomEmoji, &a.alt, None, a.text_color, !a.free));
                    set = set_id(&a.stickerset);
                }
                base::DocumentAttribute::DocumentAttributeImageSize(a) => image = Some((a.w, a.h)),
                base::DocumentAttribute::DocumentAttributeVideo(a) => video = Some((a.w, a.h)),
                _ => {}
            }
        }
        let (kind, emoji, mask_position, needs_repainting, is_premium) = sticker?;
        let Document { file_id, file_unique_id, id, mime_type, file_size, date, thumbs, location, .. } = document;
        let (width, height) = image.or(video).unwrap_or_default();
        Some(Sticker {
            file_id,
            file_unique_id,
            id,
            kind,
            is_animated: mime_type == "application/x-tgsticker",
            is_video: mime_type == "video/webm",
            mime_type,
            file_size,
            date,
            width,
            height,
            emoji: (!emoji.is_empty()).then(|| emoji.clone()),
            emojis: if emoji.is_empty() { Vec::new() } else { vec![emoji.clone()] },
            mask_position,
            custom_emoji_id: (kind == StickerType::CustomEmoji).then_some(id),
            needs_repainting,
            is_premium,
            thumbs,
            set_name: None,
            set_title: None,
            set,
            location,
        })
    }

    pub(crate) fn input_document(&self) -> base::InputDocument {
        input_document(&self.location)
    }
}

fn set_id(set: &base::InputStickerSet) -> Option<(i64, i64)> {
    match set {
        base::InputStickerSet::InputStickerSetID(s) => Some((s.id, s.access_hash)),
        _ => None,
    }
}

impl From<&Sticker> for FileLocation {
    fn from(sticker: &Sticker) -> Self {
        sticker.location.clone()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::Sticker;
    use crate::enums::{MaskPointType, StickerType};
    use crate::raw::{base, types};

    pub(crate) fn document(id: i64, mime_type: &str, attributes: Vec<base::DocumentAttribute>) -> base::Document {
        base::Document::Document(Box::new(types::Document {
            id,
            access_hash: 2,
            file_reference: vec![3],
            date: 4,
            mime_type: mime_type.into(),
            size: 5,
            thumbs: None,
            video_thumbs: None,
            dc_id: 2,
            attributes,
        }))
    }

    pub(crate) fn sticker_attribute(alt: &str, mask_coords: Option<base::MaskCoords>) -> base::DocumentAttribute {
        base::DocumentAttribute::DocumentAttributeSticker(Box::new(types::DocumentAttributeSticker {
            mask: mask_coords.is_some(),
            alt: alt.into(),
            stickerset: base::InputStickerSet::InputStickerSetEmpty,
            mask_coords,
        }))
    }

    fn size(w: i32, h: i32) -> base::DocumentAttribute {
        base::DocumentAttribute::DocumentAttributeImageSize(types::DocumentAttributeImageSize { w, h })
    }

    #[test]
    fn format_follows_the_flags() {
        use crate::enums::StickerFormat as F;
        let format =
            |mime: &str| Sticker::parse(&document(1, mime, vec![sticker_attribute("x", None)])).unwrap().format();
        assert_eq!(
            [format("image/webp"), format("application/x-tgsticker"), format("video/webm")],
            [F::Static, F::Animated, F::Video]
        );
    }

    #[test]
    fn parses_thumbs() {
        let thumb = types::PhotoSize { r#type: "m".into(), w: 128, h: 128, size: 900 };
        let base::Document::Document(mut raw) = document(1, "image/webp", vec![sticker_attribute("x", None)]) else {
            panic!()
        };
        raw.thumbs = Some(vec![base::PhotoSize::PhotoSize(Box::new(thumb))]);
        let sticker = Sticker::parse(&base::Document::Document(raw)).unwrap();
        assert_eq!(sticker.thumbs.len(), 1);
        assert_eq!((sticker.thumbs[0].width, sticker.thumbs[0].file_size), (128, 900));
    }

    #[test]
    fn reads_regular_mask_and_video_stickers() {
        let regular = Sticker::parse(&document(1, "image/webp", vec![sticker_attribute("😀", None), size(512, 480)]));
        let regular = regular.unwrap();
        assert_eq!((regular.kind, regular.emoji.as_deref()), (StickerType::Regular, Some("😀")));
        assert_eq!((regular.width, regular.height, regular.is_animated, regular.is_video), (512, 480, false, false));
        assert_eq!((regular.custom_emoji_id, regular.mask_position), (None, None));

        let coords = types::MaskCoords { n: 1, x: 0.0, y: 0.0, zoom: 1.0 };
        let mask = sticker_attribute("", Some(base::MaskCoords::MaskCoords(Box::new(coords))));
        let mask = Sticker::parse(&document(2, "image/webp", vec![mask])).unwrap();
        assert_eq!((mask.kind, mask.emoji), (StickerType::Mask, None));
        assert_eq!(mask.mask_position.map(|p| p.point), Some(MaskPointType::Eyes));

        let video = base::DocumentAttribute::DocumentAttributeVideo(Box::new(types::DocumentAttributeVideo {
            round_message: false,
            supports_streaming: false,
            nosound: true,
            duration: 3.0,
            w: 512,
            h: 512,
            preload_prefix_size: None,
            video_start_ts: None,
            video_codec: None,
            display_metadata: None,
        }));
        let video = Sticker::parse(&document(3, "video/webm", vec![video, sticker_attribute("🎉", None)])).unwrap();
        assert_eq!((video.width, video.is_video, video.is_animated), (512, true, false));
        assert!(!regular.is_premium);

        let effect = types::VideoSize { r#type: "f".into(), w: 512, h: 512, size: 9, video_start_ts: None };
        let mut premium = document(5, "image/webp", vec![sticker_attribute("🔥", None)]);
        let base::Document::Document(raw) = &mut premium else { unreachable!() };
        raw.video_thumbs = Some(vec![base::VideoSize::VideoSize(Box::new(effect))]);
        assert!(Sticker::parse(&premium).unwrap().is_premium);
    }

    #[test]
    fn reads_custom_emoji_and_skips_other_files() {
        let emoji = types::DocumentAttributeCustomEmoji {
            free: false,
            text_color: true,
            alt: "⭐".into(),
            stickerset: base::InputStickerSet::InputStickerSetEmpty,
        };
        let emoji = base::DocumentAttribute::DocumentAttributeCustomEmoji(Box::new(emoji));
        let emoji = Sticker::parse(&document(9, "application/x-tgsticker", vec![emoji])).unwrap();
        assert_eq!((emoji.kind, emoji.custom_emoji_id), (StickerType::CustomEmoji, Some(9)));
        assert!(emoji.needs_repainting && emoji.is_animated && emoji.is_premium);
        let base::InputDocument::InputDocument(input) = emoji.input_document() else { panic!("no input document") };
        assert_eq!((input.id, input.access_hash, input.file_reference.as_slice()), (9, 2, &[3][..]));

        assert!(Sticker::parse(&document(4, "application/pdf", vec![size(1, 1)])).is_none());
        assert!(Sticker::parse(&base::Document::DocumentEmpty(types::DocumentEmpty { id: 4 })).is_none());
    }

    #[test]
    fn carries_its_set_and_emoji() {
        let set = types::InputStickerSetID { id: 10, access_hash: 11 };
        let stickerset = base::InputStickerSet::InputStickerSetID(Box::new(set));
        let attribute =
            types::DocumentAttributeSticker { mask: false, alt: "😺".into(), stickerset, mask_coords: None };
        let attribute = base::DocumentAttribute::DocumentAttributeSticker(Box::new(attribute));
        let sticker = Sticker::parse(&document(1, "image/webp", vec![attribute])).unwrap();
        assert_eq!(sticker.set_ref(), Some(crate::types::StickerSetRef::from_id(10, 11)));
        assert_eq!(sticker.emojis, ["😺"]);

        let bare = Sticker::parse(&document(2, "image/webp", vec![sticker_attribute("", None)])).unwrap();
        assert_eq!((bare.set_ref(), bare.emojis.len()), (None, 0));
    }
}
