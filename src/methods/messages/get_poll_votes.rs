use crate::Client;
use crate::dispatcher::Entities;
use crate::errors::Result;
use crate::methods::pages::OffsetPages;
use crate::raw::{base, functions};
use crate::types::{PeerRef, PollVote};

/// Votes of a poll. Awaiting it collects the votes into a `Vec`, up to [`limit`](GetPollVotes::limit);
/// [`next`](GetPollVotes::next) reads them one at a time.
#[must_use = "a pager does nothing until it is awaited or read with next()"]
pub struct GetPollVotes<'a> {
    client: &'a Client,
    chat_id: PeerRef,
    message_id: i32,
    option: Option<Vec<u8>>,
    pages: OffsetPages<PollVote>,
}

impl Client {
    /// Lists the votes cast in the poll of a message, 50 per request.
    ///
    /// Walks every option unless [`option`](GetPollVotes::option) is set.
    ///
    /// Awaiting the pager collects every vote into a `Vec<PollVote>`.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_poll_votes("me", 10).await?;
    /// # Ok(()) }
    /// ```
    pub fn get_poll_votes(&self, chat_id: impl Into<PeerRef>, message_id: i32) -> GetPollVotes<'_> {
        GetPollVotes { client: self, chat_id: chat_id.into(), message_id, option: None, pages: OffsetPages::new(50) }
    }
}

impl GetPollVotes<'_> {
    /// Only the votes for this option, given as the option's `data` bytes.
    /// Every option is walked unless this is called.
    pub fn option(mut self, option: impl Into<Vec<u8>>) -> Self {
        self.option = Some(option.into());
        self
    }

    /// Stops after this many votes.
    /// Without it the walk runs to the last vote.
    pub fn limit(mut self, limit: usize) -> Self {
        self.pages.remaining = limit;
        self
    }

    /// Returns the next vote, fetching a page when the buffered one is used up. `None` after the last vote.
    pub async fn next(&mut self) -> Result<Option<PollVote>> {
        loop {
            if let Some(vote) = self.pages.pop() {
                return Ok(Some(vote));
            }
            let Some(limit) = self.pages.limit() else { return Ok(None) };
            let (chat_id, peer) = self.client.resolve(&self.chat_id).await?;
            self.chat_id = PeerRef::Id(chat_id);
            let request = functions::messages::GetPollVotes {
                peer,
                id: self.message_id,
                option: self.option.clone(),
                offset: self.pages.next_offset().map(Into::into),
                limit,
            };
            let base::messages::VotesList::VotesList(page) = self.client.invoke(&request).await?;
            Entities::new(self.client, page.users, page.chats);
            let queried = request.option.as_deref();
            self.pages
                .refill(page.votes, page.next_offset, |v| v.into_iter().map(|v| PollVote::parse(v, queried)).collect());
        }
    }
}

pager!(GetPollVotes, PollVote);
