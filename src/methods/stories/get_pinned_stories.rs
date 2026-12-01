use crate::Client;
use crate::types::PeerRef;

use super::get_stories_archive::StoryPages;

impl Client {
    /// Returns the pinned stories of a chat as pages fetched on demand with [`StoryPages::next`].
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_pinned_stories("me").await?;
    /// # Ok(()) }
    /// ```
    pub fn get_pinned_stories(&self, chat_id: impl Into<PeerRef>) -> StoryPages<'_> {
        StoryPages::new(self, chat_id.into(), false)
    }
}
