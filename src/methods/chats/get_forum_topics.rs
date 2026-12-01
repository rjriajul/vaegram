use crate::Client;
use crate::dispatcher::Entities;
use crate::errors::Result;
use crate::methods::pages::DialogPages;
use crate::raw::{base, functions, types};
use crate::types::{ForumTopic, PeerRef};

/// Topics of a forum. Awaiting it collects the topics into a `Vec`, up to [`limit`](GetForumTopics::limit);
/// [`next`](GetForumTopics::next) reads them one at a time.
#[must_use = "a pager does nothing until it is awaited or read with next()"]
pub struct GetForumTopics<'a> {
    client: &'a Client,
    chat_id: PeerRef,
    offset_topic: i32,
    icon_emoji_id: Option<i64>,
    closed: Option<bool>,
    pages: DialogPages<ForumTopic>,
}

impl Client {
    /// Starts reading the topics of a forum supergroup.
    ///
    /// Awaiting the pager collects every topic into a `Vec<ForumTopic>`.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_forum_topics("me").await?;
    /// # Ok(()) }
    /// ```
    pub fn get_forum_topics(&self, chat_id: impl Into<PeerRef>) -> GetForumTopics<'_> {
        GetForumTopics {
            client: self,
            chat_id: chat_id.into(),
            offset_topic: 0,
            icon_emoji_id: None,
            closed: None,
            pages: DialogPages::new(),
        }
    }
}

impl GetForumTopics<'_> {
    /// Stops after this many topics in total.
    /// Without it every topic is read.
    pub fn limit(mut self, limit: usize) -> Self {
        self.pages.remaining = limit;
        self
    }

    /// Only returns topics whose icon is this custom emoji.
    /// Without it the field is left out of the request, so topics with any icon match.
    pub fn icon_emoji_id(mut self, icon_emoji_id: i64) -> Self {
        self.icon_emoji_id = Some(icon_emoji_id);
        self
    }

    /// Only returns closed topics when true, only open ones when false.
    /// Without it topics of both states are returned.
    pub fn closed(mut self, closed: bool) -> Self {
        self.closed = Some(closed);
        self
    }

    /// Returns the next topic, or `None` once the list or the limit is exhausted.
    pub async fn next(&mut self) -> Result<Option<ForumTopic>> {
        loop {
            if let Some(topic) = self.pages.pop() {
                return Ok(Some(topic));
            }
            let Some(limit) = self.pages.limit() else { return Ok(None) };
            let (chat_id, peer) = self.client.resolve(&self.chat_id).await?;
            self.chat_id = PeerRef::Id(chat_id);
            let request = functions::messages::GetForumTopics {
                peer,
                q: None,
                icon_emoji_id: self.icon_emoji_id,
                closed: self.closed,
                offset_date: self.pages.offset_date,
                offset_id: self.pages.offset_id,
                offset_topic: self.offset_topic,
                limit,
            };
            let base::messages::ForumTopics::ForumTopics(page) = self.client.invoke(&request).await?;
            let page = *page;
            let (last_page, next) = (page.topics.len() < limit as usize, cursor(&page));
            let entities = Entities::new(self.client, page.users, page.chats);
            let topics = page.topics.into_iter().filter_map(|t| ForumTopic::parse(t, &entities)).collect();
            let moved = self.pages.advance(topics, last_page, next.map(|(date, id, _)| (date, id)))?;
            if let (true, Some((_, _, topic))) = (moved, next) {
                self.offset_topic = topic;
            }
        }
    }
}

pager!(GetForumTopics, ForumTopic);

// A deleted topic has no date or top message to continue from, so the cursor comes from the last one that exists.
fn cursor(page: &types::messages::ForumTopics) -> Option<(i32, i32, i32)> {
    let topic = page.topics.iter().rev().find_map(|t| match t {
        base::ForumTopic::ForumTopic(t) => Some(t),
        base::ForumTopic::ForumTopicDeleted(_) => None,
    })?;
    let message_date = page.messages.iter().find_map(|m| match m {
        base::Message::Message(m) if m.id == topic.top_message => Some(m.date),
        base::Message::MessageService(m) if m.id == topic.top_message => Some(m.date),
        _ => None,
    });
    let date = match message_date {
        Some(date) if !page.order_by_create_date => date,
        _ => topic.date,
    };
    Some((date, topic.top_message, topic.id))
}
