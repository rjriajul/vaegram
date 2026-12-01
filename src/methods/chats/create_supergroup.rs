use crate::Client;
use crate::errors::Result;
use crate::types::Chat;

impl Client {
    /// Creates a supergroup and returns it as a [`Chat`].
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.create_supergroup("Cat Club", "A chat about cats.").await?;
    /// # Ok(()) }
    /// ```
    pub async fn create_supergroup(&self, title: impl Into<String>, description: impl Into<String>) -> Result<Chat> {
        super::create_channel::create(self, title.into(), description.into(), false).await
    }
}
