use crate::Client;
use crate::errors::Result;
use crate::methods::accepted;
use crate::raw::functions;

impl Client {
    /// Removes the business account's greeting message.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.delete_business_greeting_message().await?;
    /// # Ok(()) }
    /// ```
    pub async fn delete_business_greeting_message(&self) -> Result<()> {
        accepted(self.invoke(&functions::account::UpdateBusinessGreetingMessage { message: None }).await?)
    }
}
