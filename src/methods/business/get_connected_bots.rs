use crate::Client;
use crate::dispatcher::Entities;
use crate::errors::Result;
use crate::raw::{base, functions};
use crate::types::ConnectedBot;

impl Client {
    /// Returns the bots connected to the account's business profile.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_connected_bots().await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_connected_bots(&self) -> Result<Vec<ConnectedBot>> {
        let base::account::ConnectedBots::ConnectedBots(b) =
            self.invoke(&functions::account::GetConnectedBots {}).await?;
        let b = *b;
        let entities = Entities::new(self, b.users, Vec::new());
        Ok(b.connected_bots.into_iter().map(|bot| ConnectedBot::parse(bot, &entities)).collect())
    }
}
