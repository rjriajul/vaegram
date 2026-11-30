use crate::Client;
use crate::dispatcher::Entities;
use crate::errors::Result;
use crate::methods::pages::OffsetPages;
use crate::raw::{base, functions};
use crate::types::{PeerRef, StoryViewer};

/// Viewers of a story, fetched 100 at a time. Awaiting it collects the viewers into a `Vec`, up to
/// [`limit`](GetStoryViewers::limit); [`next`](GetStoryViewers::next) reads them one at a time.
#[must_use = "a pager does nothing until it is awaited or read with next()"]
pub struct GetStoryViewers<'a> {
    client: &'a Client,
    chat_id: PeerRef,
    story_id: i32,
    pages: OffsetPages<StoryViewer>,
}

impl Client {
    /// Lists the people who viewed a story you posted, fetched on demand with [`GetStoryViewers::next`].
    ///
    /// Awaiting the pager collects every viewer into a `Vec<StoryViewer>`.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_story_viewers("me", 10).await?;
    /// # Ok(()) }
    /// ```
    pub fn get_story_viewers(&self, chat_id: impl Into<PeerRef>, story_id: i32) -> GetStoryViewers<'_> {
        GetStoryViewers { client: self, chat_id: chat_id.into(), story_id, pages: OffsetPages::new(100) }
    }
}

impl GetStoryViewers<'_> {
    /// Stops after this many viewers in total.
    /// The default reads them all.
    pub fn limit(mut self, limit: usize) -> Self {
        self.pages.remaining = limit;
        self
    }

    /// Returns the next [`StoryViewer`], or `None` when the viewers or the `limit` run out.
    pub async fn next(&mut self) -> Result<Option<StoryViewer>> {
        loop {
            if let Some(viewer) = self.pages.pop() {
                return Ok(Some(viewer));
            }
            let Some(limit) = self.pages.limit() else { return Ok(None) };
            let (chat_id, peer) = self.client.resolve(&self.chat_id).await?;
            self.chat_id = PeerRef::Id(chat_id);
            let request = functions::stories::GetStoryViewsList {
                just_contacts: false,
                reactions_first: false,
                forwards_first: false,
                peer,
                q: None,
                id: self.story_id,
                offset: self.pages.next_offset().unwrap_or_default().into(),
                limit,
            };
            let base::stories::StoryViewsList::StoryViewsList(page) = self.client.invoke(&request).await?;
            let entities = Entities::new(self.client, page.users, page.chats);
            // Public forwards and reposts share the list but aren't viewers.
            let parse = |views: Vec<_>| views.into_iter().filter_map(|v| StoryViewer::parse(v, &entities)).collect();
            self.pages.refill(page.views, page.next_offset, parse);
        }
    }
}

pager!(GetStoryViewers, StoryViewer);
