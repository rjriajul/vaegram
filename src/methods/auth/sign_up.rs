use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::User;

impl Client {
    /// Creates an account for a new number, then signs in and saves the session.
    ///
    /// Pass the `phone_code_hash` of the login code, after [`sign_in`](Client::sign_in) failed with
    /// `Error::SignUpRequired`.
    ///
    /// Returns the new `User`.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _user = client.sign_up("+15551234567", "phone_code_hash", "Alice", "Smith").await?;
    /// # Ok(()) }
    /// ```
    pub async fn sign_up(
        &self,
        phone_number: &str,
        phone_code_hash: &str,
        first_name: &str,
        last_name: &str,
    ) -> Result<User> {
        let request = functions::auth::SignUp {
            no_joined_notifications: false,
            auto_code_entry: false,
            phone_number: phone_number.into(),
            phone_code_hash: phone_code_hash.into(),
            first_name: first_name.into(),
            last_name: last_name.into(),
        };
        let auth = self.invoke(&request).await?;
        self.authorized(auth).await
    }
}

#[cfg(test)]
mod tests {
    use crate::Client;
    use crate::raw::{Serializable, functions};

    #[tokio::test]
    async fn sends_the_names_with_the_code_hash() {
        let (client, mut sent) = Client::recording_raw();
        let _ = client.sign_up("8801", "hash", "Ada", "").await;
        let expected = functions::auth::SignUp {
            no_joined_notifications: false,
            auto_code_entry: false,
            phone_number: "8801".into(),
            phone_code_hash: "hash".into(),
            first_name: "Ada".into(),
            last_name: String::new(),
        };
        assert_eq!(sent.recv().await.unwrap(), expected.to_bytes());
    }
}
