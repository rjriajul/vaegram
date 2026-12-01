use crate::Client;
use crate::errors::Result;
use crate::raw::{base, functions};
use crate::types::{InlineMessageId, InlineQueryResult};

impl Client {
    /// Sends the message a Mini App asked the bot to send for the user.
    ///
    /// Returns the [`InlineMessageId`] of the sent message, or `None` if Telegram doesn't report one.
    ///
    /// ```no_run
    /// # async fn f(
    /// #     client: &vaegram::Client,
    /// #     result: vaegram::types::InlineQueryResult,
    /// # ) -> vaegram::Result<()> {
    /// let result = client.answer_web_app_query("web_app_query_id", result).await?;
    /// # Ok(()) }
    /// ```
    pub async fn answer_web_app_query(
        &self,
        web_app_query_id: impl Into<String>,
        result: impl Into<InlineQueryResult>,
    ) -> Result<Option<InlineMessageId>> {
        let request = functions::messages::SendWebViewResultMessage {
            bot_query_id: web_app_query_id.into(),
            result: result.into().write(self).await?,
        };
        let base::WebViewMessageSent::WebViewMessageSent(sent) = self.invoke(&request).await?;
        Ok(sent.msg_id.map(InlineMessageId))
    }
}
