use crate::enums::FileType;
use crate::file_id::{FileId, ThumbnailSource, unique_id};
use crate::raw::base;
use crate::types::{FileLocation, Thumbnail};

use super::thumbnail::full_size;

/// A photo, represented by its largest size.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct Photo {
    /// File id to download or resend the photo with.
    pub file_id: String,
    /// Stable for this photo here, but not equal to the Bot API's `file_unique_id` for it.
    pub file_unique_id: String,
    /// Telegram's id of the photo.
    pub id: i64,
    /// Width of the largest size, in pixels.
    pub width: i32,
    /// Height of the largest size, in pixels.
    pub height: i32,
    /// File size of the largest size, in bytes.
    pub file_size: i64,
    /// Unix time the photo was uploaded.
    pub date: i32,
    /// Smaller sizes of the photo.
    pub thumbs: Vec<Thumbnail>,
    pub(crate) location: FileLocation,
}

impl Photo {
    /// Whether `parse` gives a photo: one with a size to download, which a stripped or cached-only photo lacks.
    pub(crate) fn is_downloadable(photo: &base::Photo) -> bool {
        let base::Photo::Photo(p) = photo else { return false };
        full_size(&p.sizes).is_some_and(|size| !size.0.is_empty())
    }

    /// Reads a photo from its TL object, such as one in the answer to a raw `invoke`. `None` for an empty photo and
    /// for one with no size to download.
    ///
    /// ```
    /// use vaegram::raw::{base, types};
    /// use vaegram::types::Photo;
    ///
    /// let empty = base::Photo::PhotoEmpty(types::PhotoEmpty { id: 7 });
    /// assert!(Photo::parse(&empty).is_none());
    /// ```
    ///
    /// Experimental (`unstable-raw`): may change or go away in any release.
    #[cfg(feature = "unstable-raw")]
    pub fn parse(photo: &base::Photo) -> Option<Photo> {
        Photo::parse_photo(photo)
    }

    #[cfg(not(feature = "unstable-raw"))]
    pub(crate) fn parse(photo: &base::Photo) -> Option<Photo> {
        Photo::parse_photo(photo)
    }

    fn parse_photo(photo: &base::Photo) -> Option<Photo> {
        let base::Photo::Photo(p) = photo else { return None };
        let (thumb_size, width, height, file_size) = full_size(&p.sizes)?;
        let source = ThumbnailSource::Thumbnail { file_type: FileType::Photo, size: thumb_size.chars().next()? };
        let file_id = FileId {
            thumbnail_source: Some(source),
            ..FileId::new(FileType::Photo, p.dc_id, p.id, p.access_hash, &p.file_reference)
        };
        Some(Photo {
            file_id: file_id.encode(),
            file_unique_id: unique_id(p.id),
            id: p.id,
            width,
            height,
            file_size,
            date: p.date,
            thumbs: Thumbnail::from_photo(p),
            location: FileLocation { file_size: Some(file_size), ..FileLocation::from(&file_id) },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Photo;
    use crate::raw::{base, types};

    #[test]
    fn a_photo_without_a_size_to_download_is_none() {
        let stripped = types::PhotoStrippedSize { r#type: "i".into(), bytes: vec![1, 2, 3] };
        let unnamed = types::PhotoSize { r#type: String::new(), w: 1, h: 1, size: 1 };
        let sizes = [
            Vec::new(),
            vec![base::PhotoSize::PhotoStrippedSize(Box::new(stripped))],
            vec![base::PhotoSize::PhotoSize(Box::new(unnamed))],
        ];
        for sizes in sizes {
            let raw = types::Photo::new(7, 8, Vec::new(), 0, sizes, 2);
            assert_eq!(Photo::parse(&base::Photo::Photo(Box::new(raw))), None);
        }
        assert_eq!(Photo::parse(&base::Photo::PhotoEmpty(types::PhotoEmpty { id: 7 })), None);
    }

    #[test]
    fn parses_thumbs() {
        let size = |letter: &str, w, h, bytes| {
            base::PhotoSize::PhotoSize(Box::new(types::PhotoSize { r#type: letter.into(), w, h, size: bytes }))
        };
        let raw = types::Photo {
            has_stickers: false,
            id: 7,
            access_hash: 8,
            file_reference: vec![9],
            date: 0,
            sizes: vec![size("s", 90, 60, 1_000), size("x", 1280, 853, 90_000)],
            video_sizes: None,
            dc_id: 2,
        };
        let photo = Photo::parse(&base::Photo::Photo(Box::new(raw))).unwrap();
        assert_eq!((photo.width, photo.height), (1280, 853));
        assert_eq!(photo.thumbs.len(), 1);
        assert_eq!((photo.thumbs[0].width, photo.thumbs[0].height), (90, 60));
        assert_ne!(photo.thumbs[0].file_unique_id, photo.file_unique_id);
    }
}
