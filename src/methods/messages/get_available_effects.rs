use crate::Client;
use crate::errors::Result;
use crate::raw::{base, functions};
use crate::types::AvailableEffect;

impl Client {
    /// Returns the message effects Telegram offers.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_available_effects().await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_available_effects(&self) -> Result<Vec<AvailableEffect>> {
        match self.invoke(&functions::messages::GetAvailableEffects { hash: 0 }).await? {
            base::messages::AvailableEffects::AvailableEffects(e) => {
                Ok(e.effects.into_iter().map(AvailableEffect::parse).collect())
            }
            base::messages::AvailableEffects::AvailableEffectsNotModified => Ok(Vec::new()),
        }
    }
}
