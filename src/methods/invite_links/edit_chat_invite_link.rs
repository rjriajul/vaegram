use crate::Client;
use crate::errors::Result;
use crate::methods::pages::wire_limit;
use crate::raw::functions;
use crate::types::{ChatInviteLink, PeerRef};

/// Options left unset keep their current value.
#[must_use = "a request does nothing until it is awaited"]
pub struct EditChatInviteLink<'a> {
    client: &'a Client,
    chat_id: PeerRef,
    invite_link: String,
    name: Option<String>,
    expire_date: Option<i32>,
    member_limit: Option<i32>,
    creates_join_request: Option<bool>,
}

impl Client {
    /// Edits an invite link of the chat.
    ///
    /// Awaiting it returns the updated [`ChatInviteLink`].
    ///
    /// A client in Bot API mode sends `editChatInviteLink`, which sets every option at once: one left unset goes
    /// back to none (no name, expiry or member limit, no approval), instead of keeping its value.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.edit_chat_invite_link("me", "https://t.me/+abcdefghij").await?;
    /// # Ok(()) }
    /// ```
    pub fn edit_chat_invite_link(
        &self,
        chat_id: impl Into<PeerRef>,
        invite_link: impl Into<String>,
    ) -> EditChatInviteLink<'_> {
        EditChatInviteLink {
            client: self,
            chat_id: chat_id.into(),
            invite_link: invite_link.into(),
            name: None,
            expire_date: None,
            member_limit: None,
            creates_join_request: None,
        }
    }
}

impl EditChatInviteLink<'_> {
    /// New title of the link, up to 32 characters.
    /// Without it the field is left out of the request.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Unix time after which the link stops working, 0 for never.
    /// Without it the field is left out of the request.
    pub fn expire_date(mut self, date: i32) -> Self {
        self.expire_date = Some(date);
        self
    }

    /// Caps how many users can join through the link, from 1 to 99999; 0 removes the limit.
    /// Without it the field is left out of the request.
    pub fn member_limit(mut self, limit: usize) -> Self {
        self.member_limit = Some(wire_limit(limit));
        self
    }

    /// Makes joins through the link wait for admin approval; `false` lets users in directly.
    /// Without it the field is left out of the request.
    pub fn creates_join_request(mut self, creates_join_request: bool) -> Self {
        self.creates_join_request = Some(creates_join_request);
        self
    }

    async fn send(self) -> Result<ChatInviteLink> {
        let request = functions::messages::EditExportedChatInvite {
            revoked: false,
            peer: self.client.resolve_peer(self.chat_id).await?,
            link: self.invite_link,
            expire_date: self.expire_date,
            usage_limit: self.member_limit,
            request_needed: self.creates_join_request,
            title: self.name,
        };
        ChatInviteLink::parse_edited(self.client, self.client.invoke(&request).await?)
    }
}

into_future!(EditChatInviteLink, ChatInviteLink);
