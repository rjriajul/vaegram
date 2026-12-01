use crate::Client;
use crate::dispatcher::Entities;
use crate::errors::Result;
use crate::methods::pages::OffsetPages;
use crate::raw::{base, functions};
use crate::types::{ChatInviteLink, PeerRef};

const LINKS_LIMIT: usize = 100;

/// Invite links an admin created, built by [`Client::get_chat_admin_invite_links`].
///
/// Awaiting it collects the links into a `Vec`, up to [`limit`](GetChatAdminInviteLinks::limit);
/// [`next`](GetChatAdminInviteLinks::next) reads them one at a time. Links are fetched 100 to a page.
#[must_use = "a pager does nothing until it is awaited or read with next()"]
pub struct GetChatAdminInviteLinks<'a> {
    client: &'a Client,
    chat_id: PeerRef,
    admin_id: PeerRef,
    revoked: bool,
    // Built on the first page and moved along by each one after.
    request: Option<functions::messages::GetExportedChatInvites>,
    seen: usize,
    // Room for the public join requests entry in the retried first page, which holds no link otherwise.
    extra: i32,
    // The cursor lives in `request`, so the pages only track whether there are more.
    pages: OffsetPages<ChatInviteLink, ()>,
}

impl Client {
    /// Lists the invite links an admin created in a chat.
    ///
    /// Awaiting the pager collects every link into a `Vec<ChatInviteLink>`.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_chat_admin_invite_links("me", 123456789).await?;
    /// # Ok(()) }
    /// ```
    pub fn get_chat_admin_invite_links(
        &self,
        chat_id: impl Into<PeerRef>,
        admin_id: impl Into<PeerRef>,
    ) -> GetChatAdminInviteLinks<'_> {
        GetChatAdminInviteLinks {
            client: self,
            chat_id: chat_id.into(),
            admin_id: admin_id.into(),
            revoked: false,
            request: None,
            seen: 0,
            extra: 0,
            pages: OffsetPages::starting_at(LINKS_LIMIT, ()),
        }
    }
}

impl GetChatAdminInviteLinks<'_> {
    /// Lists the revoked links instead of the active ones.
    /// Off unless called.
    pub fn revoked(mut self) -> Self {
        self.revoked = true;
        self
    }

    /// Stops after this many links in total.
    /// The default reads them all.
    pub fn limit(mut self, limit: usize) -> Self {
        self.pages.remaining = limit;
        self
    }

    /// Returns the next link, or `None` once the links or the limit run out.
    pub async fn next(&mut self) -> Result<Option<ChatInviteLink>> {
        let client = self.client;
        loop {
            if let Some(link) = self.pages.pop() {
                return Ok(Some(link));
            }
            let Some(limit) = self.pages.limit() else { return Ok(None) };
            let request = match self.request.take() {
                Some(request) => request,
                None => functions::messages::GetExportedChatInvites {
                    revoked: self.revoked,
                    peer: client.resolve(&self.chat_id).await?.1,
                    admin_id: client.resolve_user(&self.admin_id).await?,
                    offset_date: None,
                    offset_link: None,
                    limit: 0,
                },
            };
            let request = self.request.insert(request);
            request.limit = limit + std::mem::take(&mut self.extra);
            let base::messages::ExportedChatInvites::ExportedChatInvites(page) = client.invoke(&*request).await?;
            let page = *page;
            self.seen += page.invites.len();
            let had_placeholder =
                page.invites.iter().any(|i| matches!(i, base::ExportedChatInvite::ChatInvitePublicJoinRequests));
            let next = page.invites.iter().rev().find_map(|invite| match invite {
                base::ExportedChatInvite::ChatInviteExported(i) => Some((i.date, i.link.clone())),
                base::ExportedChatInvite::ChatInvitePublicJoinRequests => None,
            });
            let entities = Entities::new(client, page.users, Vec::new());
            let mut links = Vec::with_capacity(page.invites.len());
            for invite in page.invites {
                match invite {
                    // Not an invite link, so there's nothing to list; it still counts toward `count`.
                    base::ExportedChatInvite::ChatInvitePublicJoinRequests => {}
                    invite => links.push(ChatInviteLink::parse(invite, &entities)?),
                }
            }
            let mut more = None;
            if let Some((date, link)) = next {
                // Same cursor again would fetch the same page forever.
                let repeated =
                    request.offset_date == Some(date) && request.offset_link.as_deref() == Some(link.as_str());
                if self.seen < usize::try_from(page.count).unwrap_or(0) && !repeated {
                    (request.offset_date, request.offset_link) = (Some(date), Some(link));
                    more = Some(());
                }
            }
            if more.is_none()
                && had_placeholder
                && links.is_empty()
                && request.offset_date.is_none()
                && request.limit == 1
            {
                // A first page of only the placeholder has no cursor; ask again with room for a real link.
                if self.seen < usize::try_from(page.count).unwrap_or(0) {
                    self.seen = 0;
                    self.extra = 1;
                    more = Some(());
                }
            }
            self.pages.push(links, more);
        }
    }
}

pager!(GetChatAdminInviteLinks, ChatInviteLink);
