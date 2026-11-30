use crate::Client;
use crate::errors::Result;
use crate::methods::accepted;
use crate::raw::{base, functions, types};

impl Client {
    /// Sets the intro shown in an empty chat with the business account, without a sticker.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.set_business_intro("Cat Club", "Hi! How can we help?").await?;
    /// # Ok(()) }
    /// ```
    pub async fn set_business_intro(&self, title: impl Into<String>, message: impl Into<String>) -> Result<()> {
        let intro = types::InputBusinessIntro { title: title.into(), description: message.into(), sticker: None };
        let intro = Some(base::InputBusinessIntro::InputBusinessIntro(Box::new(intro)));
        accepted(self.invoke(&functions::account::UpdateBusinessIntro { intro }).await?)
    }
}
