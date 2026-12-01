use crate::Client;
use crate::crypto::random;
use crate::errors::Result;
use crate::raw::{base, functions};
use crate::types::{PeerRef, Story};

/// Request built by [`Client::repost_business_story`]. Awaiting it returns the new [`Story`].
#[must_use = "a request does nothing until it is awaited"]
pub struct RepostBusinessStory<'a> {
    client: &'a Client,
    business_connection_id: String,
    from_chat_id: PeerRef,
    from_story_id: i32,
    active_period: i32,
    post_to_chat_page: bool,
    protect_content: bool,
}

impl Client {
    /// Reposts a story to the business account behind a connection, visible to everyone.
    ///
    /// The account the story comes from must be connected to the same bot.
    ///
    /// In Bot API mode (`ClientBuilder::bot_api`) the returned story holds its chat, id, dates and the reposted
    /// story's id: the Bot API answers with the story's chat and id alone.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.repost_business_story("business_connection_id", -1001234567890, 10, 86400).await?;
    /// # Ok(()) }
    /// ```
    pub fn repost_business_story(
        &self,
        business_connection_id: impl Into<String>,
        from_chat_id: impl Into<PeerRef>,
        from_story_id: i32,
        active_period: i32,
    ) -> RepostBusinessStory<'_> {
        RepostBusinessStory {
            client: self,
            business_connection_id: business_connection_id.into(),
            from_chat_id: from_chat_id.into(),
            from_story_id,
            active_period,
            post_to_chat_page: false,
            protect_content: false,
        }
    }
}

impl RepostBusinessStory<'_> {
    /// Keeps the story on the account's profile after it expires.
    /// Off unless called.
    pub fn post_to_chat_page(mut self) -> Self {
        self.post_to_chat_page = true;
        self
    }

    /// Stops viewers from forwarding or saving the story.
    /// Off unless called.
    pub fn protect_content(mut self) -> Self {
        self.protect_content = true;
        self
    }

    async fn send(self) -> Result<Story> {
        let client = self.client;
        #[cfg(feature = "bot-api")]
        if let Some(api) = client.0.bot_api.as_deref() {
            let from = (api.peer_id(client, &self.from_chat_id).await?, self.from_story_id);
            let flags = (self.post_to_chat_page, self.protect_content);
            return api.repost_story(client, &self.business_connection_id, from, self.active_period, flags).await;
        }
        let request = functions::stories::SendStory {
            pinned: self.post_to_chat_page,
            noforwards: self.protect_content,
            fwd_modified: false,
            peer: client.business_user(&self.business_connection_id).await?,
            media: base::InputMedia::InputMediaEmpty,
            media_areas: None,
            caption: None,
            entities: None,
            privacy_rules: vec![base::InputPrivacyRule::InputPrivacyValueAllowAll],
            random_id: i64::from_le_bytes(random()),
            period: Some(self.active_period),
            fwd_from_id: Some(client.resolve_peer(self.from_chat_id).await?),
            fwd_from_story: Some(self.from_story_id),
            albums: None,
            music: None,
        };
        Story::from_updates(client, client.invoke(&request).await?)
    }
}

into_future!(RepostBusinessStory, Story);
