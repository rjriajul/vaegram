use crate::Client;
use crate::errors::{Error, Result};
use crate::raw::functions;
use crate::types::FolderInviteLinkInfo;

impl Client {
    /// Looks up a folder invite link without joining.
    ///
    /// Accepts the full link or its slug. Returns what the link would add, including the chats the account
    /// hasn't joined. A link with no slug fails with `Error::InvalidArgument`.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.check_folder_invite_link("https://t.me/+abcdefghij").await?;
    /// # Ok(()) }
    /// ```
    pub async fn check_folder_invite_link(&self, invite_link: &str) -> Result<FolderInviteLinkInfo> {
        let invite =
            self.invoke(&functions::chatlists::CheckChatlistInvite { slug: slug(invite_link)?.into() }).await?;
        Ok(FolderInviteLinkInfo::parse(self, invite))
    }
}

pub(super) fn slug(link: &str) -> Result<&str> {
    let slug = link.rsplit_once(['/', '=']).map_or(link, |(_, slug)| slug);
    if slug.is_empty() {
        return Err(Error::InvalidArgument("the folder invite link has no slug"));
    }
    Ok(slug)
}
