use std::sync::PoisonError;

use crate::Client;

impl Client {
    /// Whether the client is signed in, answered from the account it last got from Telegram: no request is sent.
    ///
    /// False before a login and after [`log_out`](Client::log_out). [`is_authorized`](Client::is_authorized) is the
    /// one that asks Telegram.
    ///
    /// ```no_run
    /// # fn f(client: &vaegram::Client) {
    /// if client.is_signed_in() {
    ///     println!("signed in");
    /// }
    /// # }
    /// ```
    pub fn is_signed_in(&self) -> bool {
        self.0.me.lock().unwrap_or_else(PoisonError::into_inner).id != 0
    }
}

#[cfg(test)]
mod tests {
    use crate::Client;

    #[test]
    fn a_fresh_client_is_not_signed_in() {
        assert!(!Client::offline().is_signed_in());
    }

    #[test]
    fn the_cached_account_is_a_signed_in_client() {
        let (client, _recorder) = Client::recording();
        client.0.me.lock().unwrap().id = 1001;
        assert!(client.is_signed_in());
        client.0.me.lock().unwrap().id = 0;
        assert!(!client.is_signed_in());
    }
}
