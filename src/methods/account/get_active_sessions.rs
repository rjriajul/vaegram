use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::ActiveSessions;

impl Client {
    /// Returns the devices logged in to your account.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_active_sessions().await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_active_sessions(&self) -> Result<ActiveSessions> {
        Ok(ActiveSessions::parse(self.invoke(&functions::account::GetAuthorizations {}).await?))
    }
}
