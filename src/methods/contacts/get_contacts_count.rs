use crate::Client;
use crate::errors::Result;

impl Client {
    /// Returns how many contacts you have.
    ///
    /// Fetches the whole contact list through [`Client::get_contacts`] and counts it.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_contacts_count().await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_contacts_count(&self) -> Result<i32> {
        Ok(self.get_contacts().await?.len() as i32)
    }
}
