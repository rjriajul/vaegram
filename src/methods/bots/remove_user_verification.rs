use crate::Client;
use crate::errors::Result;
use crate::types::PeerRef;

impl Client {
    /// Removes the verification your organization gave to a user.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.remove_user_verification(123456789).await?;
    /// # Ok(()) }
    /// ```
    pub async fn remove_user_verification(&self, user_id: impl Into<PeerRef>) -> Result<()> {
        self.set_custom_verification(user_id.into(), false, None).await
    }
}
