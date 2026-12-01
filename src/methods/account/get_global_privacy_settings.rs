use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::GlobalPrivacySettings;

impl Client {
    /// Returns the account-wide privacy settings.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_global_privacy_settings().await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_global_privacy_settings(&self) -> Result<GlobalPrivacySettings> {
        let settings = self.invoke(&functions::account::GetGlobalPrivacySettings {}).await?;
        Ok(GlobalPrivacySettings::parse(settings))
    }
}
