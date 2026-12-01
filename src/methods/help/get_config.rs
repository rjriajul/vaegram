use crate::Client;
use crate::errors::Result;
use crate::raw::{base, functions};
use crate::types::Config;

impl Client {
    /// Returns the parts of Telegram's server configuration a client most often needs: data centers and limits.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_config().await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_config(&self) -> Result<Config> {
        let base::Config::Config(config) = self.invoke(&functions::help::GetConfig {}).await?;
        Ok(Config::parse(*config))
    }
}
