use crate::Client;
use crate::errors::{Error, Result};
use crate::raw::functions;
use crate::types::PeerRef;

impl Client {
    /// Pins stories to a chat's profile and returns the ids that were pinned.
    ///
    /// Fails with `Error::InvalidArgument` if `story_ids` is empty.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.pin_chat_stories("me", &[10, 11]).await?;
    /// # Ok(()) }
    /// ```
    pub async fn pin_chat_stories(&self, chat_id: impl Into<PeerRef>, story_ids: &[i32]) -> Result<Vec<i32>> {
        if story_ids.is_empty() {
            return Err(Error::InvalidArgument("pin_chat_stories needs at least one story id"));
        }
        let peer = self.resolve_peer(chat_id).await?;
        self.invoke(&functions::stories::TogglePinned { peer, id: story_ids.to_vec(), pinned: true }).await
    }
}
