use crate::Client;
use crate::errors::Result;
use crate::methods::accepted;
use crate::raw::functions;

impl Client {
    /// Turns one of your usernames on or off.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.toggle_username("my_new_bot", true).await?;
    /// # Ok(()) }
    /// ```
    pub async fn toggle_username(&self, username: impl Into<String>, active: bool) -> Result<()> {
        accepted(self.invoke(&functions::account::ToggleUsername { username: username.into(), active }).await?)
    }
}
