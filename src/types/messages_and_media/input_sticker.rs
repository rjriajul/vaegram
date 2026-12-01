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

/// A file that's already on Telegram, as [`InputSticker::existing`] takes it. A sticker or a document knows its
/// own format; a bare [`FileLocation`] doesn't, so it goes as a static one.
pub(crate) trait StickerSource {
    fn sticker_source(self) -> (FileLocation, StickerFormat);
}

impl StickerSource for FileLocation {
    fn sticker_source(self) -> (FileLocation, StickerFormat) {
        (self, StickerFormat::Static)
    }
}

impl StickerSource for &FileLocation {
    fn sticker_source(self) -> (FileLocation, StickerFormat) {
        (FileLocation::clone(self), StickerFormat::Static)
    }
}

impl StickerSource for Sticker {
    fn sticker_source(self) -> (FileLocation, StickerFormat) {
        let format = self.format();
        ((&self).into(), format)
    }
}

impl StickerSource for &Sticker {
    fn sticker_source(self) -> (FileLocation, StickerFormat) {
        (self.into(), self.format())
    }
}

impl StickerSource for Document {
    fn sticker_source(self) -> (FileLocation, StickerFormat) {
        (&self).sticker_source()
    }
}

impl StickerSource for &Document {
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

// Other files `existing` takes say nothing about a sticker's format, so they go as a static one.
macro_rules! static_sticker_source {
    ($($ty:ty),* $(,)?) => {
        $(
            impl StickerSource for &$ty {
                fn sticker_source(self) -> (FileLocation, StickerFormat) {
                    (self.into(), StickerFormat::Static)
                }
            }
        )*
    };
}

static_sticker_source!(Animation, Audio, FileId, LivePhoto, Photo, Video, VideoNote, Voice);

impl<'a> InputSticker<'a> {
    /// Creates a sticker from a new file.
    ///
    /// `emoji` holds the one to twenty emoji the sticker stands for, written one after another.
    pub fn new(sticker: impl Into<Upload<'a>>, emoji: impl Into<String>) -> Self {
        InputSticker::with_file(StickerFile::Upload(sticker.into()), emoji.into())
    }

    /// Creates a sticker that's already on Telegram, taken from a [`Sticker`], a [`Document`] or a
    /// [`FileLocation`] instead of uploaded.
    ///
    /// The format comes from the sticker or document, which knows whether it's static, animated or a video; a bare
    /// [`FileLocation`] doesn't say, so it goes as a static one.
    #[allow(private_bounds)]
    pub fn existing(sticker: impl StickerSource, emoji: impl Into<String>) -> Self {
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
