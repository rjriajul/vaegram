use crate::Client;
use crate::methods::GetChatGifts;

impl Client {
    /// Lists the gifts of the business account behind this connection.
    ///
    /// Takes the same filters as [`Client::get_chat_gifts`] and pages the same way.
    ///
    /// Awaiting the pager collects every gift into a `Vec<OwnedGift>`.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_business_account_gifts("business_connection_id").await?;
    /// # Ok(()) }
    /// ```
    pub fn get_business_account_gifts(&self, business_connection_id: impl Into<String>) -> GetChatGifts<'_> {
        GetChatGifts::new(self, None, Some(business_connection_id.into()))
    }
}
