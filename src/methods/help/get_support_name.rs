use crate::Client;
use crate::errors::Result;
use crate::raw::{base, functions};

impl Client {
    /// Returns the name of the support account.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_support_name().await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_support_name(&self) -> Result<String> {
        let base::help::SupportName::SupportName(s) = self.invoke(&functions::help::GetSupportName {}).await?;
        Ok(s.name)
    }
}
