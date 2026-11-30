use crate::Client;
use crate::enums::ChatJoinRequestResult;
use crate::errors::Result;
use crate::methods::accepted;
use crate::raw::functions;

impl Client {
    /// Answers a chat join request query.
    ///
    /// `result` approves the request, declines it, or queues it for the chat to decide later.
    ///
    /// ```no_run
    /// # async fn f(
    /// #     client: &vaegram::Client,
    /// #     result: vaegram::enums::ChatJoinRequestResult,
    /// # ) -> vaegram::Result<()> {
    /// client.answer_chat_join_request_query(1234567890, result).await?;
    /// # Ok(()) }
    /// ```
    pub async fn answer_chat_join_request_query(&self, query_id: i64, result: ChatJoinRequestResult) -> Result<()> {
        accepted(self.invoke(&functions::bots::SetJoinChatResults { query_id, result: result.write() }).await?)
    }
}
