use crate::Client;
use crate::errors::Result;
use crate::methods::accepted;
use crate::raw::{base, functions, types};
use crate::types::PeerRef;

impl Client {
    /// Sets the order of the pinned dialogs of Saved Messages, first to last.
    ///
    /// With `force` set, pinned dialogs that `chat_ids` leaves out are unpinned; without it they keep their pin.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.reorder_pinned_saved_dialogs(vec![123456789_i64], true).await?;
    /// # Ok(()) }
    /// ```
    pub async fn reorder_pinned_saved_dialogs(
        &self,
        chat_ids: impl IntoIterator<Item = impl Into<PeerRef>>,
        force: bool,
    ) -> Result<()> {
        let peers = self.resolve_peers(chat_ids).await?.into_iter();
        let order = peers
            .map(|peer| base::InputDialogPeer::InputDialogPeer(Box::new(types::InputDialogPeer { peer })))
            .collect();
        accepted(self.invoke(&functions::messages::ReorderPinnedSavedDialogs { force, order }).await?)
    }
}

#[cfg(test)]
mod tests {
    use crate::Client;
    use crate::raw::{Serializable, base, functions, types};

    fn dialog(chat_id: i64) -> base::InputDialogPeer {
        let peer = base::InputPeer::InputPeerChat(types::InputPeerChat { chat_id });
        base::InputDialogPeer::InputDialogPeer(Box::new(types::InputDialogPeer { peer }))
    }

    #[tokio::test]
    async fn sends_the_dialogs_in_order() {
        let (client, mut sent) = Client::scripted_raw(vec![Ok(true.to_bytes()), Ok(true.to_bytes())]);
        client.reorder_pinned_saved_dialogs([-6_i64, -5], false).await.unwrap();
        client.reorder_pinned_saved_dialogs(vec![-5_i64], true).await.unwrap();
        let first = functions::messages::ReorderPinnedSavedDialogs { force: false, order: vec![dialog(6), dialog(5)] };
        let second = functions::messages::ReorderPinnedSavedDialogs { force: true, order: vec![dialog(5)] };
        assert_eq!(sent.try_recv().unwrap(), first.to_bytes());
        assert_eq!(sent.try_recv().unwrap(), second.to_bytes());
    }
}
