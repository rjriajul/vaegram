use crate::Client;
use crate::storage::session_string;

impl Client {
    /// Returns the session as one `VAE_…` string, to start from later with `.session_string(…)`.
    ///
    /// It is the account's auth key: anyone with it is logged in as you.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.export_session_string();
    /// # Ok(()) }
    /// ```
    pub fn export_session_string(&self) -> String {
        session_string::export(&self.session_data())
    }
}
