use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::PeerRef;

impl Client {
    /// Moves a chat's stories back from the hidden list to the main one.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.show_chat_stories("me").await?;
    /// # Ok(()) }
    /// ```
    pub async fn show_chat_stories(&self, chat_id: impl Into<PeerRef>) -> Result<()> {
        let peer = self.resolve_peer(chat_id).await?;
        self.invoke(&functions::stories::TogglePeerStoriesHidden { peer, hidden: false }).await?;
        Ok(())
    }
}
