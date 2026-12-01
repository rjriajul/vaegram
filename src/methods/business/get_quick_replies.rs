use crate::Client;
use crate::errors::Result;
use crate::raw::{base, functions};
use crate::types::QuickReply;

impl Client {
    /// Returns the account's quick reply shortcuts.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_quick_replies().await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_quick_replies(&self) -> Result<Vec<QuickReply>> {
        match self.invoke(&functions::messages::GetQuickReplies { hash: 0 }).await? {
            base::messages::QuickReplies::QuickReplies(q) => {
                Ok(q.quick_replies.into_iter().map(QuickReply::parse).collect())
            }
            base::messages::QuickReplies::QuickRepliesNotModified => Ok(Vec::new()),
        }
    }
}
