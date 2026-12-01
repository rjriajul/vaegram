use crate::Client;
use crate::errors::Result;
use crate::raw::{base, functions, types};
use crate::types::PeerRef;

impl Client {
    /// Pins a dialog of Saved Messages to the top.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.pin_saved_dialog("me").await?;
    /// # Ok(()) }
    /// ```
    pub async fn pin_saved_dialog(&self, chat_id: impl Into<PeerRef>) -> Result<()> {
        self.toggle_saved_dialog_pin(chat_id, true).await
    }

    pub(crate) async fn toggle_saved_dialog_pin(&self, chat_id: impl Into<PeerRef>, pinned: bool) -> Result<()> {
        let peer = types::InputDialogPeer { peer: self.resolve_peer(chat_id).await? };
        let peer = base::InputDialogPeer::InputDialogPeer(Box::new(peer));
        self.invoke(&functions::messages::ToggleSavedDialogPin { pinned, peer }).await?;
        Ok(())
    }
}
