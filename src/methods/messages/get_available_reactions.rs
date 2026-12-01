use crate::Client;
use crate::errors::Result;
use crate::raw::{base, functions};
use crate::types::AvailableReaction;

impl Client {
    /// Returns the reactions Telegram offers.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_available_reactions().await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_available_reactions(&self) -> Result<Vec<AvailableReaction>> {
        match self.invoke(&functions::messages::GetAvailableReactions { hash: 0 }).await? {
            base::messages::AvailableReactions::AvailableReactions(r) => {
                Ok(r.reactions.into_iter().map(AvailableReaction::parse).collect())
            }
            base::messages::AvailableReactions::AvailableReactionsNotModified => Ok(Vec::new()),
        }
    }
}
