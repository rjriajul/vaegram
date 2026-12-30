use crate::Client;
use crate::errors::{Error, Result};
use crate::raw::{base, functions};
use crate::types::User;

impl Client {
    /// Signs in with the code Telegram sent.
    ///
    /// Saves the session and returns the signed-in user. Fails with `Error::SignUpRequired` if the number has no
    /// account yet. Call [`sign_up`](Client::sign_up) then.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.sign_in("+15551234567", "phone_code_hash", "12345").await?;
    /// # Ok(()) }
    /// ```
    pub async fn sign_in(&self, phone_number: &str, phone_code_hash: &str, phone_code: &str) -> Result<User> {
        let auth = self.sign_in_raw(phone_number, phone_code_hash, phone_code).await?;
        self.authorized(auth).await
    }

    /// Telegram's answer as it came, so a sign-up still has the terms of service it was shown.
    pub(crate) async fn sign_in_raw(
        &self,
        phone_number: &str,
        phone_code_hash: &str,
        phone_code: &str,
    ) -> Result<base::auth::Authorization> {
        let request = functions::auth::SignIn {
            auto_code_entry: false,
            phone_number: phone_number.into(),
            phone_code_hash: phone_code_hash.into(),
            phone_code: Some(phone_code.into()),
            email_verification: None,
        };
        self.invoke(&request).await
    }

    pub(crate) async fn authorized(&self, auth: base::auth::Authorization) -> Result<User> {
        Ok(User::from_raw(self, self.authorized_raw(auth).await?))
    }

    /// Records the account and saves the session, without building the friendly `User` a login that drops it
    /// doesn't need.
    pub(crate) async fn authorized_raw(&self, auth: base::auth::Authorization) -> Result<base::User> {
        match auth {
            base::auth::Authorization::Authorization(a) => {
                self.set_me(&a.user);
                self.save().await?;
                Ok(a.user)
            }
            base::auth::Authorization::AuthorizationSignUpRequired(_) => Err(Error::SignUpRequired),
        }
    }
}
