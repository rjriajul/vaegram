use crate::Client;
use crate::errors::Result;
use crate::methods::accepted;
use crate::raw::{base, functions};
use crate::types::PeerRef;

impl Client {
    /// Shows a channel on your profile. Passing `None` removes it.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.set_personal_channel(None).await?;
    /// # Ok(()) }
    /// ```
    pub async fn set_personal_channel(&self, chat_id: Option<PeerRef>) -> Result<()> {
        let channel = match chat_id {
            Some(chat_id) => self.resolve_channel(&chat_id).await?,
            None => base::InputChannel::InputChannelEmpty,
        };
        accepted(self.invoke(&functions::account::UpdatePersonalChannel { channel }).await?)
    }
}
