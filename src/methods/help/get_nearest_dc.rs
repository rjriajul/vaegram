use crate::Client;
use crate::errors::Result;
use crate::raw::{base, functions};
use crate::types::NearestDc;

impl Client {
    /// Returns the nearest data center, the connected one, and the detected country.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_nearest_dc().await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_nearest_dc(&self) -> Result<NearestDc> {
        let base::NearestDc::NearestDc(dc) = self.invoke(&functions::help::GetNearestDc {}).await?;
        Ok(NearestDc { country: dc.country, this_dc: dc.this_dc, nearest_dc: dc.nearest_dc })
    }
}
