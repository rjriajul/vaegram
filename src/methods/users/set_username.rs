use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::User;

impl Client {
    /// Changes your username and returns the updated [`User`].
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.set_username("my_new_bot").await?;
    /// # Ok(()) }
    /// ```
    pub async fn set_username(&self, username: impl Into<String>) -> Result<User> {
        let user = self.invoke(&functions::account::UpdateUsername { username: username.into() }).await?;
        Ok(User::from_raw(self, user))
    }
}
