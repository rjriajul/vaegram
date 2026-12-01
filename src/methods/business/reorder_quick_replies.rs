use crate::Client;
use crate::errors::{Error, Result};
use crate::methods::accepted;
use crate::raw::functions;

impl Client {
    /// Sets the order of the quick reply shortcuts to `shortcut_ids`.
    ///
    /// Fails with `Error::InvalidArgument` if `shortcut_ids` is empty.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.reorder_quick_replies(vec![10, 11]).await?;
    /// # Ok(()) }
    /// ```
    pub async fn reorder_quick_replies(&self, shortcut_ids: impl IntoIterator<Item = i32>) -> Result<()> {
        let order: Vec<i32> = shortcut_ids.into_iter().collect();
        if order.is_empty() {
            return Err(Error::InvalidArgument("reorder_quick_replies needs at least one shortcut id"));
        }
        accepted(self.invoke(&functions::messages::ReorderQuickReplies { order }).await?)
    }
}
