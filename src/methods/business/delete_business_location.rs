use crate::Client;
use crate::errors::Result;
use crate::methods::accepted;
use crate::raw::functions;

impl Client {
    /// Removes the business account's location.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.delete_business_location().await?;
    /// # Ok(()) }
    /// ```
    pub async fn delete_business_location(&self) -> Result<()> {
        accepted(self.invoke(&functions::account::UpdateBusinessLocation { geo_point: None, address: None }).await?)
    }
}
