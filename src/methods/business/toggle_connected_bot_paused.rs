use crate::Client;
use crate::errors::Result;
use crate::methods::accepted;
use crate::raw::functions;
use crate::types::PeerRef;

impl Client {
    /// Pauses the connected business bot in one chat, or resumes it if `paused` is false.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.toggle_connected_bot_paused("me", true).await?;
    /// # Ok(()) }
    /// ```
    pub async fn toggle_connected_bot_paused(&self, chat_id: impl Into<PeerRef>, paused: bool) -> Result<()> {
        let peer = self.resolve_peer(chat_id).await?;
        accepted(self.invoke(&functions::account::ToggleConnectedBotPaused { peer, paused }).await?)
    }
}
