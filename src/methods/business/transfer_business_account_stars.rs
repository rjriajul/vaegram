use crate::Client;
use crate::errors::{Error, Result};
use crate::raw::{base, types};

impl Client {
    /// Transfers Stars from the business account behind a connection to this bot.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.transfer_business_account_stars("business_connection_id", 100).await?;
    /// # Ok(()) }
    /// ```
    pub async fn transfer_business_account_stars(
        &self,
        business_connection_id: impl Into<String>,
        star_count: i64,
    ) -> Result<()> {
        // Inside the connection inputUserSelf means the business user, so name the bot explicitly.
        let bot = match self.get_me_raw().await? {
            base::User::User(u) => match u.access_hash {
                Some(access_hash) => types::InputUser { user_id: u.id, access_hash },
                None => return Err(Error::Unexpected("get_me returned the bot without an access hash")),
            },
            _ => return Err(Error::Unexpected("get_me returned an empty user")),
        };
        let invoice = base::InputInvoice::InputInvoiceBusinessBotTransferStars(Box::new(
            types::InputInvoiceBusinessBotTransferStars {
                bot: base::InputUser::InputUser(Box::new(bot)),
                stars: star_count,
            },
        ));
        self.pay_with_stars(Some(business_connection_id.into()), invoice).await
    }
}
