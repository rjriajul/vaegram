use super::get_similar_channels::parse_channels;
use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::Chat;

impl Client {
    /// Returns the groups you can link to a channel as its discussion group.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_suitable_discussion_chats().await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_suitable_discussion_chats(&self) -> Result<Vec<Chat>> {
        let found = self.invoke(&functions::channels::GetGroupsForDiscussion {}).await?;
        Ok(parse_channels(self, found))
    }
}
