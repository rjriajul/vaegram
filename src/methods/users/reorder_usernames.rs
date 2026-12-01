use crate::Client;
use crate::errors::Result;
use crate::methods::accepted;
use crate::raw::functions;

impl Client {
    /// Reorders your usernames. `order` lists them, without the `@`, in the order to show them.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client, order: Vec<String>) -> vaegram::Result<()> {
    /// client.reorder_usernames(vec!["alice".to_owned(), "alice_bot".to_owned()]).await?;
    /// # Ok(()) }
    /// ```
    pub async fn reorder_usernames<S: Into<String>>(&self, order: impl IntoIterator<Item = S>) -> Result<()> {
        accepted(
            self.invoke(&functions::account::ReorderUsernames { order: order.into_iter().map(Into::into).collect() })
                .await?,
        )
    }
}
