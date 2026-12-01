use crate::Client;
use crate::errors::Result;
use crate::methods::advanced::ChatPeer;
use crate::raw::{base, functions};
use crate::types::PeerRef;

impl Client {
    /// Leaves a basic group, supergroup or channel.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.leave_chat("me").await?;
    /// # Ok(()) }
    /// ```
    pub async fn leave_chat(&self, chat_id: impl Into<PeerRef>) -> Result<()> {
        match self.resolve_chat(&chat_id.into()).await? {
            ChatPeer::Group(chat_id) => {
                let user_id = base::InputUser::InputUserSelf;
                self.invoke(&functions::messages::DeleteChatUser { revoke_history: false, chat_id, user_id }).await?;
            }
            ChatPeer::Channel(channel) => {
                self.invoke(&functions::channels::LeaveChannel { channel }).await?;
            }
        }
        Ok(())
    }
}
