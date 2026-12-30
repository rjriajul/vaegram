use crate::Client;
use crate::enums::CallbackQueryMode;
use crate::errors::{Error, Result};
use crate::raw::functions;

/// Request built by [`Client::set_bot_settings`].
#[must_use = "a request does nothing until it is awaited"]
pub struct SetBotSettings<'a> {
    client: &'a Client,
    request: functions::bots::SetBotSettings,
}

impl Client {
    /// Changes this bot's settings, the ones @BotFather also offers.
    ///
    /// A setting left unset keeps its current value. Setting none fails with `Error::InvalidArgument`.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.set_bot_settings().supports_inline_queries(true).inline_query_placeholder("Search cats...").await?;
    /// # Ok(()) }
    /// ```
    pub fn set_bot_settings(&self) -> SetBotSettings<'_> {
        SetBotSettings { client: self, request: functions::bots::SetBotSettings::default() }
    }
}

impl SetBotSettings<'_> {
    /// Turns inline mode on or off.
    pub fn supports_inline_queries(mut self, supports_inline_queries: bool) -> Self {
        self.request.inline_mode = Some(supports_inline_queries);
        self
    }

    /// Sets the text shown in the input field after the bot's username.
    ///
    /// An empty one brings the default placeholder back.
    pub fn inline_query_placeholder(mut self, placeholder: impl Into<String>) -> Self {
        self.request.inline_placeholder = Some(placeholder.into());
        self
    }

    /// Asks users for their location with every inline query, or stops asking.
    pub fn needs_inline_query_location(mut self, needs_inline_query_location: bool) -> Self {
        self.request.inline_geo = Some(needs_inline_query_location);
        self
    }

    /// Sends the bot one in this many of the inline results users choose.
    ///
    /// Must be 1, 10, 100 or 1000, or 0 to send none; awaiting with another value fails with
    /// `Error::InvalidArgument`.
    pub fn inline_feedback_share_denominator(mut self, denominator: i32) -> Self {
        self.request.inline_feedback = Some(denominator);
        self
    }

    /// Lets users add the bot to groups, or stops them.
    pub fn can_join_groups(mut self, can_join_groups: bool) -> Self {
        self.request.nochats = Some(!can_join_groups);
        self
    }

    /// Shows the bot every group message when `true`, which turns privacy mode off.
    pub fn can_read_all_group_messages(mut self, can_read_all_group_messages: bool) -> Self {
        self.request.chat_history = Some(can_read_all_group_messages);
        self
    }

    /// Lets users connect the bot to their account to manage it, or stops them.
    pub fn can_connect_to_business(mut self, can_connect_to_business: bool) -> Self {
        self.request.business = Some(can_connect_to_business);
        self
    }

    /// Lets the bot create and control other bots, or stops it.
    pub fn can_manage_bots(mut self, can_manage_bots: bool) -> Self {
        self.request.can_manage_bots = Some(can_manage_bots);
        self
    }

    /// Accepts guest queries from chats the bot isn't in, or stops accepting them.
    pub fn supports_guest_queries(mut self, supports_guest_queries: bool) -> Self {
        self.request.guestchat = Some(supports_guest_queries);
        self
    }

    /// Lets chats assign the bot to process their join requests, or stops them.
    pub fn supports_join_request_queries(mut self, supports_join_request_queries: bool) -> Self {
        self.request.guard = Some(supports_join_request_queries);
        self
    }

    /// Turns forum topics in private chats with the bot on or off.
    pub fn has_topics_enabled(mut self, has_topics_enabled: bool) -> Self {
        self.request.forum_view = Some(has_topics_enabled);
        self
    }

    /// Lets users create and delete topics in private chats with the bot, or stops them.
    pub fn allows_users_to_create_topics(mut self, allows_users_to_create_topics: bool) -> Self {
        self.request.forum_can_manage_topics = Some(allows_users_to_create_topics);
        self
    }

    /// Shows topics in private chats with the bot in a sidebar, or stops showing them there.
    pub fn has_topic_sidebar(mut self, has_topic_sidebar: bool) -> Self {
        self.request.forum_sidebar = Some(has_topic_sidebar);
        self
    }

    /// Lets the bot talk to other bots in groups, private chats and through business accounts, or stops it.
    pub fn can_communicate_with_bots(mut self, can_communicate_with_bots: bool) -> Self {
        self.request.bot_to_bot_communication_mode = Some(can_communicate_with_bots);
        self
    }

    /// Sets how the bot receives callback queries from buttons in messages it sent.
    pub fn callback_query_mode(mut self, mode: CallbackQueryMode) -> Self {
        self.request.callback_mode = Some(mode.write());
        self
    }

    async fn send(self) -> Result<()> {
        if self.request == functions::bots::SetBotSettings::default() {
            return Err(Error::InvalidArgument("set_bot_settings needs at least one setting"));
        }
        if !matches!(self.request.inline_feedback, None | Some(0 | 1 | 10 | 100 | 1000)) {
            return Err(Error::InvalidArgument("inline_feedback_share_denominator must be 0, 1, 10, 100 or 1000"));
        }
        self.client.invoke(&self.request).await?;
        Ok(())
    }
}

into_future!(SetBotSettings, ());
