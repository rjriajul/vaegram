use crate::Client;
use crate::dispatcher::Entities;
use crate::errors::Result;
use crate::raw::{base, functions};
use crate::types::MyBoost;

impl Client {
    /// Returns the boost slots of the account and the chats they are applied to.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_my_boosts().await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_my_boosts(&self) -> Result<Vec<MyBoost>> {
        let boosts = self.invoke(&functions::premium::GetMyBoosts {}).await?;
        Ok(my_boosts(self, boosts))
    }
}

pub(super) fn my_boosts(client: &Client, raw: base::premium::MyBoosts) -> Vec<MyBoost> {
    let base::premium::MyBoosts::MyBoosts(raw) = raw;
    let entities = Entities::new(client, raw.users, raw.chats);
    raw.my_boosts.iter().map(|base::MyBoost::MyBoost(b)| MyBoost::parse(b, &entities)).collect()
}
