use crate::Client;
use crate::errors::Result;
use crate::methods::accepted;
use crate::raw::functions;

impl Client {
    /// Logs out one device by its session id.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.terminate_session(1234567890).await?;
    /// # Ok(()) }
    /// ```
    pub async fn terminate_session(&self, session_id: i64) -> Result<()> {
        accepted(self.invoke(&functions::account::ResetAuthorization { hash: session_id }).await?)
    }
}

#[cfg(test)]
mod tests {
    use crate::Client;
    use crate::raw::{Serializable, functions};

    #[tokio::test]
    async fn sends_the_session_hash() {
        let (client, mut sent) = Client::recording_raw();
        let _ = client.terminate_session(-77).await;
        assert_eq!(sent.recv().await.unwrap(), functions::account::ResetAuthorization { hash: -77 }.to_bytes());
    }
}
