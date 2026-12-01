use crate::Client;
use crate::errors::Result;
use crate::methods::accepted;
use crate::raw::functions;
use crate::types::PeerRef;

impl Client {
    /// Deletes every welcome message of the chat.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.delete_all_welcome_messages("me").await?;
    /// # Ok(()) }
    /// ```
    pub async fn delete_all_welcome_messages(&self, chat_id: impl Into<PeerRef>) -> Result<()> {
        let request = functions::ephemeral::DeleteAllWelcomeMessages { peer: self.resolve_peer(chat_id).await? };
        accepted(self.invoke(&request).await?)
    }
}

#[cfg(test)]
mod tests {
    use crate::Client;
    use crate::errors::{Error, RpcError};
    use crate::raw::functions::ephemeral::DeleteAllWelcomeMessages;
    use crate::raw::{Serializable, base, types};

    #[tokio::test]
    async fn sends_the_chat() {
        let (client, mut rx) = Client::scripted_raw(vec![Ok(true.to_bytes())]);
        client.delete_all_welcome_messages(-5_i64).await.unwrap();
        let peer = base::InputPeer::InputPeerChat(types::InputPeerChat { chat_id: 5 });
        assert_eq!(rx.try_recv().unwrap(), DeleteAllWelcomeMessages { peer }.to_bytes());
    }

    #[tokio::test]
    async fn telegram_errors_come_back_unchanged() {
        let (client, _rx) = Client::scripted_raw(vec![Err(Error::Rpc(RpcError::parse(400, "PEER_ID_INVALID")))]);
        let result = client.delete_all_welcome_messages(-5_i64).await;
        assert!(matches!(&result, Err(Error::Rpc(e)) if e.name == "PEER_ID_INVALID"), "{result:?}");
    }
}
