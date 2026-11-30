use crate::Client;
use crate::errors::Result;
use crate::raw::{base, functions};

impl Client {
    /// Returns how many days of inactivity pass before Telegram deletes your account.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_account_ttl().await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_account_ttl(&self) -> Result<i32> {
        let base::AccountDaysTTL::AccountDaysTTL(ttl) = self.invoke(&functions::account::GetAccountTTL {}).await?;
        Ok(ttl.days)
    }
}
