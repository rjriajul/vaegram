use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::GlobalPrivacySettings;

impl Client {
    /// Replaces the account-wide privacy settings and returns the ones Telegram stored.
    ///
    /// ```no_run
    /// # async fn f(
    /// #     client: &vaegram::Client,
    /// #     settings: vaegram::types::GlobalPrivacySettings,
    /// # ) -> vaegram::Result<()> {
    /// let _ = client.set_global_privacy_settings(settings).await?;
    /// # Ok(()) }
    /// ```
    pub async fn set_global_privacy_settings(&self, settings: GlobalPrivacySettings) -> Result<GlobalPrivacySettings> {
        let request = functions::account::SetGlobalPrivacySettings { settings: settings.write() };
        Ok(GlobalPrivacySettings::parse(self.invoke(&request).await?))
    }
}
