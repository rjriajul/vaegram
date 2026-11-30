use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::PeerRef;

impl Client {
    /// Marks a chat as read up to `message_id` for the business account behind a connection.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.read_business_message("business_connection_id", "me", 10).await?;
    /// # Ok(()) }
    /// ```
    pub async fn read_business_message(
        &self,
        business_connection_id: impl Into<String>,
        chat_id: impl Into<PeerRef>,
        message_id: i32,
    ) -> Result<()> {
        let business_connection_id: String = business_connection_id.into();
        let (_, peer) = self.resolve(&chat_id.into()).await?;
        let request = functions::messages::ReadHistory { peer, max_id: message_id };
        self.invoke_business(Some(&business_connection_id), request).await?;
        Ok(())
    }
}
