#[cfg(feature = "unstable-raw")]
impl crate::Client {
    /// Remembers the users and chats a raw answer came with, so later calls can name them by id or username.
    ///
    /// Friendly methods do this with their own answers; [`invoke`](Self::invoke) doesn't. A `min` user or channel is
    /// skipped, as its access hash works only for the message it came with. In a client with a session on disk they are
    /// saved with the rest.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// use vaegram::raw::{base, functions};
    ///
    /// let request = functions::contacts::ResolveUsername { username: "telegram".into(), referer: None };
    /// let base::contacts::ResolvedPeer::ResolvedPeer(found) = client.invoke(&request).await?;
    /// client.remember_peers(&found.users, &found.chats);
    /// # Ok(()) }
    /// ```
    pub fn remember_peers(&self, users: &[crate::raw::base::User], chats: &[crate::raw::base::Chat]) {
        crate::dispatcher::remember_peers(self, users, chats);
    }
}

#[cfg(all(test, feature = "unstable-raw"))]
mod tests {
    use crate::Client;
    use crate::raw::{Serializable, base, types};

    /// A user with an access hash, a username and these flags as well.
    fn user(id: i64, flags: u32) -> base::User {
        let mut buf = Vec::new();
        (flags | 1 | 1 << 3).serialize(&mut buf);
        0u32.serialize(&mut buf);
        id.serialize(&mut buf);
        7i64.serialize(&mut buf);
        format!("user{id}").serialize(&mut buf);
        base::User::User(Box::new(types::User::deserialize_bare(&mut &buf[..]).unwrap()))
    }

    #[tokio::test]
    async fn a_remembered_user_is_reached_by_id_and_name() {
        let client = Client::offline();
        assert!(client.resolve_peer(100).await.is_err());
        const MIN: u32 = 1 << 20;
        client.remember_peers(&[user(100, 0), user(200, MIN)], &[]);
        let peer = base::InputPeer::InputPeerUser(Box::new(types::InputPeerUser { user_id: 100, access_hash: 7 }));
        assert_eq!(client.resolve_peer(100).await.unwrap(), peer);
        assert_eq!(client.resolve_peer("@user100").await.unwrap(), peer);
        // The hash of a min user is no good outside its message.
        assert!(client.resolve_peer(200).await.is_err());
    }
}
