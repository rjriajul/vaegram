use std::fmt;
use std::hash::{Hash, Hasher};
use std::str::FromStr;

use crate::errors::{Error, Result};
use crate::raw::{Serializable, base, types};
use crate::utils::{base64url_decode, base64url_encode};

/// Prints and parses as the Bot API `inline_message_id` string.
#[derive(Debug, Clone, PartialEq)]
pub struct InlineMessageId(pub(crate) base::InputBotInlineMessageID);

impl InlineMessageId {
    /// Returns the data center the message lives on.
    pub fn dc_id(&self) -> i32 {
        match &self.0 {
            base::InputBotInlineMessageID::InputBotInlineMessageID(m) => m.dc_id,
            base::InputBotInlineMessageID::InputBotInlineMessageID64(m) => m.dc_id,
        }
    }

    /// Returns the id of the message's owner, as Telegram sent it. `None` for the older, 32-bit form of the id, which
    /// packs the owner and the message into one number.
    pub fn owner_id(&self) -> Option<i64> {
        match &self.0 {
            base::InputBotInlineMessageID::InputBotInlineMessageID(_) => None,
            base::InputBotInlineMessageID::InputBotInlineMessageID64(m) => Some(m.owner_id),
        }
    }

    /// Returns the id of the message. `None` for the older, 32-bit form of the id, as with
    /// [`owner_id`](Self::owner_id).
    pub fn message_id(&self) -> Option<i32> {
        match &self.0 {
            base::InputBotInlineMessageID::InputBotInlineMessageID(_) => None,
            base::InputBotInlineMessageID::InputBotInlineMessageID64(m) => Some(m.id),
        }
    }

    /// Returns the access hash that lets the bot edit the message. Both forms of the id have one.
    pub fn access_hash(&self) -> i64 {
        match &self.0 {
            base::InputBotInlineMessageID::InputBotInlineMessageID(m) => m.access_hash,
            base::InputBotInlineMessageID::InputBotInlineMessageID64(m) => m.access_hash,
        }
    }

    /// Whether this is the zeroed id the Bot API layer builds for an `inline_message_id` it can't decode, which
    /// names no message and can't be edited.
    pub(crate) fn is_placeholder(&self) -> bool {
        match &self.0 {
            base::InputBotInlineMessageID::InputBotInlineMessageID(m) => {
                m.dc_id == 0 && m.id == 0 && m.access_hash == 0
            }
            base::InputBotInlineMessageID::InputBotInlineMessageID64(m) => {
                m.dc_id == 0 && m.owner_id == 0 && m.id == 0 && m.access_hash == 0
            }
        }
    }
}

// The TL type has only integer fields, so its derived `PartialEq` is a full equivalence. `Hash` names every field,
// so a field added to the schema stops the build here and both impls get a second look.
impl Eq for InlineMessageId {}

impl Hash for InlineMessageId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match &self.0 {
            base::InputBotInlineMessageID::InputBotInlineMessageID(m) => {
                let types::InputBotInlineMessageID { dc_id, id, access_hash } = &**m;
                (dc_id, id, access_hash).hash(state)
            }
            base::InputBotInlineMessageID::InputBotInlineMessageID64(m) => {
                let types::InputBotInlineMessageID64 { dc_id, owner_id, id, access_hash } = &**m;
                (dc_id, owner_id, id, access_hash).hash(state)
            }
        }
    }
}

impl fmt::Display for InlineMessageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The Bot API string is the bare TL body, so the constructor id is dropped and the length tells them apart.
        f.write_str(&base64url_encode(&self.0.to_bytes()[4..]))
    }
}

/// Serializes as the Bot API `inline_message_id` string.
#[cfg(feature = "serde")]
impl serde::Serialize for InlineMessageId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl FromStr for InlineMessageId {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let bytes = base64url_decode(s).ok_or(Error::InvalidArgument("inline message id isn't base64url"))?;
        let buf = &mut &bytes[..];
        let damaged = |_| Error::InvalidArgument("inline message id is damaged");
        let id = match bytes.len() {
            20 => base::InputBotInlineMessageID::InputBotInlineMessageID(Box::new(
                types::InputBotInlineMessageID::deserialize_bare(buf).map_err(damaged)?,
            )),
            24 => base::InputBotInlineMessageID::InputBotInlineMessageID64(Box::new(
                types::InputBotInlineMessageID64::deserialize_bare(buf).map_err(damaged)?,
            )),
            _ => return Err(Error::InvalidArgument("inline message id has the wrong length")),
        };
        Ok(InlineMessageId(id))
    }
}

#[cfg(test)]
mod tests {
    use super::InlineMessageId;
    use crate::raw::{base, types};

    #[test]
    fn matches_bot_api_strings() {
        let id64 = types::InputBotInlineMessageID64 { dc_id: 2, owner_id: 123456789, id: 42, access_hash: -987654321 };
        let id64 = InlineMessageId(base::InputBotInlineMessageID::InputBotInlineMessageID64(Box::new(id64)));
        assert_eq!(id64.to_string(), "AgAAABXNWwcAAAAAKgAAAE-XIcX_____");
        assert_eq!("AgAAABXNWwcAAAAAKgAAAE-XIcX_____".parse::<InlineMessageId>().unwrap(), id64);

        let id = types::InputBotInlineMessageID { dc_id: 4, id: -5, access_hash: 7 };
        let id = InlineMessageId(base::InputBotInlineMessageID::InputBotInlineMessageID(Box::new(id)));
        assert_eq!(id.to_string(), "BAAAAPv_________BwAAAAAAAAA");
        assert_eq!("BAAAAPv_________BwAAAAAAAAA".parse::<InlineMessageId>().unwrap(), id);
        assert_eq!(id.dc_id(), 4);

        assert!("BAAA".parse::<InlineMessageId>().is_err());
        assert!("not base64!".parse::<InlineMessageId>().is_err());
    }

    #[test]
    fn getters_read_the_parts_each_form_has() {
        let parts = |s: &str| {
            let id: InlineMessageId = s.parse().unwrap();
            (id.dc_id(), id.owner_id(), id.message_id(), id.access_hash())
        };
        assert_eq!(parts("AgAAABXNWwcAAAAAKgAAAE-XIcX_____"), (2, Some(123456789), Some(42), -987654321));
        assert_eq!(parts("BAAAAPv_________BwAAAAAAAAA"), (4, None, None, 7));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn serializes_as_the_bot_api_string() {
        let id = types::InputBotInlineMessageID { dc_id: 4, id: -5, access_hash: 7 };
        let id = InlineMessageId(base::InputBotInlineMessageID::InputBotInlineMessageID(Box::new(id)));
        assert_eq!(serde_json::to_value(&id).unwrap(), "BAAAAPv_________BwAAAAAAAAA");
    }
}
