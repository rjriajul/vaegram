use crate::Client;
use crate::errors::Result;
use crate::methods::accepted;
use crate::raw::functions;

impl Client {
    /// Removes the business account's opening hours.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.delete_business_opening_hours().await?;
    /// # Ok(()) }
    /// ```
    pub async fn delete_business_opening_hours(&self) -> Result<()> {
        accepted(self.invoke(&functions::account::UpdateBusinessWorkHours { business_work_hours: None }).await?)
    }
}
