use crate::Client;
use crate::errors::{Error, Result};
use crate::raw::functions;
use crate::types::PeerRef;

impl Client {
    /// Counts you as a viewer of the given stories.
    ///
    /// Fails with `Error::InvalidArgument` if `story_ids` is empty.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.view_stories("me", &[10, 11]).await?;
    /// # Ok(()) }
    /// ```
    pub async fn view_stories(&self, chat_id: impl Into<PeerRef>, story_ids: &[i32]) -> Result<()> {
        if story_ids.is_empty() {
            return Err(Error::InvalidArgument("view_stories needs at least one story id"));
        }
        let peer = self.resolve_peer(chat_id).await?;
        self.invoke(&functions::stories::IncrementStoryViews { peer, id: story_ids.to_vec() }).await?;
        Ok(())
    }
}
