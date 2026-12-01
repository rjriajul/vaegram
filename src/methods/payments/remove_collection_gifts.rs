use crate::Client;
use crate::errors::{Error, Result};
use crate::raw::functions;
use crate::types::{GiftCollection, PeerRef};

impl Client {
    /// Takes gifts out of a gift collection and returns the updated [`GiftCollection`].
    ///
    /// The gifts stay on the profile. Fails with `Error::InvalidArgument` if `owned_gift_ids` is empty.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.remove_collection_gifts("me", 10, vec!["owned_gift_id"]).await?;
    /// # Ok(()) }
    /// ```
    pub async fn remove_collection_gifts(
        &self,
        owner_id: impl Into<PeerRef>,
        collection_id: i32,
        owned_gift_ids: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Result<GiftCollection> {
        let stargift = self.input_saved_gifts(owned_gift_ids).await?;
        if stargift.is_empty() {
            return Err(Error::InvalidArgument("remove_collection_gifts needs at least one owned gift id"));
        }
        let peer = self.resolve_peer(owner_id).await?;
        let request = functions::payments::UpdateStarGiftCollection {
            peer,
            collection_id,
            title: None,
            delete_stargift: Some(stargift),
            add_stargift: None,
            order: None,
        };
        Ok(GiftCollection::parse(self.invoke(&request).await?))
    }
}

#[cfg(test)]
mod tests {
    use super::super::create_gift_collection::tests::{best, collection_reply, gifts};
    use super::super::set_gift_collection_name::tests::update;
    use crate::Client;
    use crate::errors::Error;

    #[tokio::test]
    async fn removes_only() {
        let (client, mut sent) = Client::scripted_raw(vec![Ok(collection_reply())]);
        assert_eq!(client.remove_collection_gifts("me", 4, &["9", "PlushPepe-3"]).await.unwrap(), best());
        assert_eq!(sent.try_recv().unwrap(), update(None, Some(gifts()), None, None));
    }

    #[tokio::test]
    async fn no_gifts_is_refused_without_a_request() {
        let (client, mut sent) = Client::scripted_raw(Vec::new());
        let refused = client.remove_collection_gifts("me", 4, Vec::<String>::new()).await;
        assert!(matches!(refused, Err(Error::InvalidArgument(_))));
        assert!(sent.try_recv().is_err());
    }
}
