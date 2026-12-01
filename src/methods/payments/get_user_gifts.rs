use crate::Client;
use crate::methods::GetChatGifts;
use crate::types::PeerRef;

impl Client {
    /// Lists the gifts on a user's profile.
    ///
    /// Same request as [`Client::get_chat_gifts`], with the same filters.
    ///
    /// Awaiting the pager collects every gift into a `Vec<OwnedGift>`.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_user_gifts(123456789).await?;
    /// # Ok(()) }
    /// ```
    pub fn get_user_gifts(&self, user_id: impl Into<PeerRef>) -> GetChatGifts<'_> {
        GetChatGifts::new(self, Some(user_id.into()), None)
    }
}
