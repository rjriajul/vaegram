use crate::enums::StickerFormat;
use crate::file_id::FileId;
use crate::types::{
    Animation, Audio, Document, FileLocation, LivePhoto, MaskPosition, Photo, Sticker, Upload, Video, VideoNote, Voice,
};

/// A sticker to put in a sticker set.
///
/// New files take their format from the extension: `.webp` or `.png` static, `.tgs` animated, `.webm` video.
#[derive(Debug, Clone)]
pub struct InputSticker<'a> {
    pub(crate) file: StickerFile<'a>,
    pub(crate) emoji: String,
    pub(crate) mask_position: Option<MaskPosition>,
    pub(crate) keywords: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) enum StickerFile<'a> {
    Upload(Upload<'a>),
    /// The format is read only over the Bot API, where `uploadStickerFile` names it; the MTProto upload carries the
    /// format in the file itself.
    Stored(FileLocation, #[cfg(feature = "bot-api")] StickerFormat),
}

// A public trait in a private module: nothing outside the crate can name it, so `ExistingSticker` stays sealed and
// `sticker_source` uncallable while `InputSticker::existing` can still use it.
pub(crate) mod private {
    use crate::enums::StickerFormat;
    use crate::types::FileLocation;

    pub trait Sealed {
        fn sticker_source(self) -> (FileLocation, StickerFormat);
    }
}

use private::Sealed;

/// A file that's already on Telegram, as [`InputSticker::existing`] takes it. Sealed: the types below are the
/// whole set.
///
/// A [`Sticker`] or a [`Document`], owned or borrowed, knows its own format. A [`FileLocation`] (owned or
/// borrowed), or a borrowed [`Animation`], [`Audio`], [`LivePhoto`], [`Photo`], [`Video`], [`VideoNote`] or
/// [`Voice`], doesn't, so it goes as a static one.
///
/// ```
/// use vaegram::types::{ExistingSticker, InputSticker};
///
/// fn smiling(sticker: impl ExistingSticker) -> InputSticker<'static> {
///     InputSticker::existing(sticker, "🙂")
/// }
/// ```
pub trait ExistingSticker: Sealed {}

impl Sealed for FileLocation {
    fn sticker_source(self) -> (FileLocation, StickerFormat) {
        (self, StickerFormat::Static)
    }
}

impl Sealed for &FileLocation {
    fn sticker_source(self) -> (FileLocation, StickerFormat) {
        (FileLocation::clone(self), StickerFormat::Static)
    }
}

impl Sealed for Sticker {
    fn sticker_source(self) -> (FileLocation, StickerFormat) {
        let format = self.format();
        ((&self).into(), format)
    }
}

impl Sealed for &Sticker {
    fn sticker_source(self) -> (FileLocation, StickerFormat) {
        (self.into(), self.format())
    }
}

impl Sealed for Document {
    fn sticker_source(self) -> (FileLocation, StickerFormat) {
        (&self).sticker_source()
    }
}

impl Sealed for &Document {
    fn sticker_source(self) -> (FileLocation, StickerFormat) {
        // The MIME type says which of the three formats the file is, as Telegram's clients read it.
        let format = match self.mime_type.as_str() {
            "application/x-tgsticker" => StickerFormat::Animated,
            "video/webm" => StickerFormat::Video,
            _ => StickerFormat::Static,
        };
        (self.into(), format)
    }
}

impl ExistingSticker for FileLocation {}
impl ExistingSticker for &FileLocation {}
impl ExistingSticker for Sticker {}
impl ExistingSticker for &Sticker {}
impl ExistingSticker for Document {}
impl ExistingSticker for &Document {}

// Other files `existing` takes say nothing about a sticker's format, so they go as a static one.
macro_rules! static_existing_sticker {
    ($($ty:ty),* $(,)?) => {
        $(
            impl Sealed for &$ty {
                fn sticker_source(self) -> (FileLocation, StickerFormat) {
                    (self.into(), StickerFormat::Static)
                }
            }

            impl ExistingSticker for &$ty {}
        )*
    };
}

static_existing_sticker!(Animation, Audio, FileId, LivePhoto, Photo, Video, VideoNote, Voice);

impl<'a> InputSticker<'a> {
    /// Creates a sticker from a new file.
    ///
    /// `emoji` holds the one to twenty emoji the sticker stands for, written one after another.
    pub fn new(sticker: impl Into<Upload<'a>>, emoji: impl Into<String>) -> Self {
        InputSticker::with_file(StickerFile::Upload(sticker.into()), emoji.into())
    }

    /// Creates a sticker that's already on Telegram, taken from a [`Sticker`], a [`Document`], a [`FileLocation`]
    /// or another [`ExistingSticker`] instead of uploaded.
    ///
    /// The format comes from the sticker or document, which knows whether it's static, animated or a video; a bare
    /// [`FileLocation`] doesn't say, so it goes as a static one.
    pub fn existing(sticker: impl ExistingSticker, emoji: impl Into<String>) -> Self {
        // Nothing reads the format over MTProto, so the field doesn't exist there.
        #[cfg(feature = "bot-api")]
        let (location, format) = sticker.sticker_source();
        #[cfg(not(feature = "bot-api"))]
        let (location, _) = sticker.sticker_source();
        #[cfg(feature = "bot-api")]
        let file = StickerFile::Stored(location, format);
        #[cfg(not(feature = "bot-api"))]
        let file = StickerFile::Stored(location);
        InputSticker::with_file(file, emoji.into())
    }

    fn with_file(file: StickerFile<'a>, emoji: String) -> Self {
        InputSticker { file, emoji, mask_position: None, keywords: None }
    }

    /// Places the sticker on a face, which makes it a mask.
    #[must_use]
    pub fn mask_position(mut self, position: MaskPosition) -> Self {
        self.mask_position = Some(position);
        self
    }

    /// Adds search keywords for the sticker, joined into one comma-separated string.
    #[must_use]
    pub fn keywords(mut self, keywords: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.keywords = Some(InputSticker::join_keywords(keywords));
        self
    }

    // Telegram keeps a sticker's keywords in one comma-separated string.
    pub(crate) fn join_keywords(keywords: impl IntoIterator<Item = impl Into<String>>) -> String {
        keywords.into_iter().map(Into::into).collect::<Vec<String>>().join(",")
    }
}
