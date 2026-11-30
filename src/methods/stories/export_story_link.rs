use crate::Client;
use crate::errors::Result;
use crate::raw::{base, functions};
use crate::types::PeerRef;

impl Client {
    /// Returns a public t.me link to a story.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.export_story_link("me", 10).await?;
    /// # Ok(()) }
    /// ```
    pub async fn export_story_link(&self, chat_id: impl Into<PeerRef>, story_id: i32) -> Result<String> {
        let peer = self.resolve_peer(chat_id).await?;
        let base::ExportedStoryLink::ExportedStoryLink(link) =
            self.invoke(&functions::stories::ExportStoryLink { peer, id: story_id }).await?;
        Ok(link.link)
    }
}
