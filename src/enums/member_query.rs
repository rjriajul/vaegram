use super::ChatMemberStatus;

/// A question about a member's place in a chat, asked of a [`ChatMember`](crate::types::ChatMember)'s `status` and
/// `is_member`: by [`ChatMember::is_in`](crate::types::ChatMember::is_in) and by the filters
/// [`member_change`](crate::filters::member_change) and [`my_member_change`](crate::filters::my_member_change).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MemberQuery {
    /// `is_member` is `true`: the user belongs to the chat now, whatever their status.
    In,
    /// `is_member` is `false`: the user has left, was banned, or carries restrictions without being in the chat.
    Out,
    /// The status is owner, administrator or member, so no restriction applies to the user.
    Unrestricted,
    /// The status is owner or administrator.
    Admin,
    /// The user belongs to the chat with the status member or restricted: neither the owner nor an administrator.
    NotAdmin,
    /// The status is restricted and the user belongs to the chat.
    RestrictedMember,
    /// The status is restricted but the user doesn't belong to the chat; Telegram keeps a supergroup's restrictions
    /// on a user who left it.
    RestrictedNonMember,
    /// The status equals this one, with `is_member` not looked at.
    Raw(ChatMemberStatus),
}

impl From<ChatMemberStatus> for MemberQuery {
    /// The same as [`MemberQuery::Raw`].
    fn from(status: ChatMemberStatus) -> MemberQuery {
        MemberQuery::Raw(status)
    }
}
