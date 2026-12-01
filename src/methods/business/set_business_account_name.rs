use crate::Client;
use crate::errors::Result;
use crate::raw::functions;

impl Client {
    /// Sets the name of the business account behind a connection. An empty `last_name` clears the last name.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.set_business_account_name("business_connection_id", "Alice", "Smith").await?;
    /// # Ok(()) }
    /// ```
    pub async fn set_business_account_name(
        &self,
        business_connection_id: impl Into<String>,
        first_name: &str,
        last_name: &str,
    ) -> Result<()> {
        let business_connection_id: String = business_connection_id.into();
        // An empty last name is how Telegram clears it.
        let request = functions::account::UpdateProfile {
            first_name: Some(first_name.into()),
            last_name: Some(last_name.into()),
            about: None,
        };
        self.invoke_business(Some(&business_connection_id), request).await?;
        Ok(())
    }
}
