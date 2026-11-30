use crate::Client;
use crate::errors::Result;
use crate::methods::accepted;
use crate::raw::functions;

impl Client {
    /// Confirms the recovery email with the code Telegram mailed to it.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.confirm_password_email("12345").await?;
    /// # Ok(()) }
    /// ```
    pub async fn confirm_password_email(&self, code: &str) -> Result<()> {
        accepted(self.invoke(&functions::account::ConfirmPasswordEmail { code: code.into() }).await?)
    }
}
