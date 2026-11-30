use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::ReactionType;

impl Client {
    /// Sets the account's default quick reaction.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.set_default_reaction("👍").await?;
    /// # Ok(()) }
    /// ```
    pub async fn set_default_reaction(&self, reaction: impl Into<ReactionType>) -> Result<()> {
        self.invoke(&functions::messages::SetDefaultReaction { reaction: reaction.into().write() }).await?;
        Ok(())
    }
}
