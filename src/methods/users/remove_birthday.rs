use crate::Client;
use crate::errors::Result;
use crate::methods::accepted;
use crate::raw::functions;

impl Client {
    /// Removes the birthday from your profile.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.remove_birthday().await?;
    /// # Ok(()) }
    /// ```
    pub async fn remove_birthday(&self) -> Result<()> {
        accepted(self.invoke(&functions::account::UpdateBirthday { birthday: None }).await?)
    }
}
