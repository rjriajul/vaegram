use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::StarPaymentOption;

impl Client {
    /// Lists the Star packages that can be bought.
    ///
    /// Returns the packages as a `Vec<StarPaymentOption>`.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_star_payment_options().await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_star_payment_options(&self) -> Result<Vec<StarPaymentOption>> {
        let options = self.invoke(&functions::payments::GetStarsTopupOptions {}).await?;
        Ok(options.into_iter().map(StarPaymentOption::parse).collect())
    }
}
