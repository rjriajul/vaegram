use crate::Client;
use crate::methods::VerifyChat;
use crate::types::PeerRef;

impl Client {
    /// Verifies a user on behalf of your organization. Returns the same request as [`Client::verify_chat`].
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.verify_user(123456789).await?;
    /// # Ok(()) }
    /// ```
    pub fn verify_user(&self, user_id: impl Into<PeerRef>) -> VerifyChat<'_> {
        self.verify_chat(user_id)
    }
}
