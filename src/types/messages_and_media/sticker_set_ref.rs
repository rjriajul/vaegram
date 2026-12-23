use crate::raw::{base, types};

/// A sticker set to look up: by its short name, by the id and access hash a [`Sticker`](crate::types::Sticker)
/// or [`StickerSet`](crate::types::StickerSet) carries, or by the emoji of an animated dice.
///
/// Make one from a short name (`"cats_by_bot".into()`), with [`Sticker::set_ref`](crate::types::Sticker::set_ref),
/// with [`StickerSet::set_ref`](crate::types::StickerSet::set_ref) or with [`dice`](Self::dice). A set's access hash
/// belongs to the account that was given it, so a reference from one client may be refused by another.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct StickerSetRef(Kind);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
enum Kind {
    Id { id: i64, access_hash: i64 },
    Name(String),
    Dice(String),
}

impl StickerSetRef {
    pub(crate) fn from_id(id: i64, access_hash: i64) -> Self {
        StickerSetRef(Kind::Id { id, access_hash })
    }

    /// Telegram's own set of animations for a dice emoji, such as `"🎲"`, `"🎯"` or `"🎰"`; the emoji
    /// [`Dice::emoji`](crate::types::Dice::emoji) holds.
    ///
    /// The first sticker is the preview, and the one at index [`Dice::value`](crate::types::Dice::value) shows that
    /// throw. The slot machine `"🎰"` is different: its stickers are the parts its picture is put together from.
    ///
    /// ```no_run
    /// use vaegram::types::StickerSetRef;
    ///
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let darts = client.get_sticker_set(StickerSetRef::dice("🎯")).await?;
    /// # Ok(()) }
    /// ```
    pub fn dice(emoji: impl Into<String>) -> Self {
        StickerSetRef(Kind::Dice(emoji.into()))
    }

    /// Telegram's id of the set, or `None` for a reference by short name or dice emoji.
    pub fn id(&self) -> Option<i64> {
        match self.0 {
            Kind::Id { id, .. } => Some(id),
            Kind::Name(_) | Kind::Dice(_) => None,
        }
    }

    /// The set's short name, or `None` for a reference by id or dice emoji.
    pub fn name(&self) -> Option<&str> {
        match &self.0 {
            Kind::Id { .. } | Kind::Dice(_) => None,
            Kind::Name(name) => Some(name),
        }
    }

    pub(crate) fn input(&self) -> base::InputStickerSet {
        match &self.0 {
            Kind::Id { id, access_hash } => {
                let id = types::InputStickerSetID { id: *id, access_hash: *access_hash };
                base::InputStickerSet::InputStickerSetID(Box::new(id))
            }
            Kind::Name(name) => crate::utils::input_sticker_set(name),
            Kind::Dice(emoji) => {
                let dice = types::InputStickerSetDice { emoticon: emoji.clone() };
                base::InputStickerSet::InputStickerSetDice(Box::new(dice))
            }
        }
    }
}

impl From<&str> for StickerSetRef {
    fn from(name: &str) -> Self {
        StickerSetRef(Kind::Name(name.to_owned()))
    }
}

impl From<String> for StickerSetRef {
    fn from(name: String) -> Self {
        StickerSetRef(Kind::Name(name))
    }
}

impl From<&String> for StickerSetRef {
    fn from(name: &String) -> Self {
        StickerSetRef(Kind::Name(name.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::StickerSetRef;
    use crate::raw::{base, types};

    #[test]
    fn names_the_set_by_id_or_short_name() {
        let by_id = StickerSetRef::from_id(10, 11);
        assert_eq!((by_id.id(), by_id.name()), (Some(10), None));
        let id = types::InputStickerSetID { id: 10, access_hash: 11 };
        assert_eq!(by_id.input(), base::InputStickerSet::InputStickerSetID(Box::new(id)));

        let by_name = StickerSetRef::from("cats_by_bot");
        assert_eq!((by_name.id(), by_name.name()), (None, Some("cats_by_bot")));
        let name = types::InputStickerSetShortName { short_name: "cats_by_bot".into() };
        assert_eq!(by_name.input(), base::InputStickerSet::InputStickerSetShortName(Box::new(name)));
        assert_eq!(by_name, StickerSetRef::from(String::from("cats_by_bot")));
    }
}
