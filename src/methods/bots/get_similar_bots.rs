use crate::Client;
use crate::errors::Result;
use crate::raw::{base, functions};
use crate::types::{PeerRef, User};

impl Client {
    /// Returns the bots Telegram recommends as similar to a bot.
    ///
    /// Returns the bots as a `Vec<User>`.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_similar_bots(123456789).await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_similar_bots(&self, bot_id: impl Into<PeerRef>) -> Result<Vec<User>> {
        let request = functions::bots::GetBotRecommendations { bot: self.resolve_user(&bot_id.into()).await? };
        let users = match self.invoke(&request).await? {
            base::users::Users::Users(u) => u.users,
            base::users::Users::UsersSlice(u) => u.users,
        };
        Ok(User::parse_all(self, users))
    }
}
