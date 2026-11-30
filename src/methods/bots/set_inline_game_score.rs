use crate::Client;
use crate::errors::Result;
use crate::methods::accepted;
use crate::raw::functions;
use crate::types::{InlineMessageId, PeerRef};

/// Request built by [`Client::set_inline_game_score`].
#[must_use = "a request does nothing until it is awaited"]
pub struct SetInlineGameScore<'a> {
    client: &'a Client,
    inline_message_id: InlineMessageId,
    user_id: PeerRef,
    score: i32,
    force: bool,
    edit_message: bool,
}

impl Client {
    /// Sets a user's score in a game sent through inline mode.
    ///
    /// Fails unless the score beats the user's current one. See [`SetInlineGameScore::force`].
    ///
    /// ```no_run
    /// # async fn f(
    /// #     client: &vaegram::Client,
    /// #     inline_message_id: vaegram::types::InlineMessageId,
    /// # ) -> vaegram::Result<()> {
    /// client.set_inline_game_score(inline_message_id, 123456789, 0).await?;
    /// # Ok(()) }
    /// ```
    pub fn set_inline_game_score(
        &self,
        inline_message_id: InlineMessageId,
        user_id: impl Into<PeerRef>,
        score: i32,
    ) -> SetInlineGameScore<'_> {
        SetInlineGameScore {
            client: self,
            inline_message_id,
            user_id: user_id.into(),
            score,
            force: false,
            edit_message: true,
        }
    }
}

impl SetInlineGameScore<'_> {
    /// Sets the score even if it's lower than the user's current one.
    ///
    /// Off unless called.
    pub fn force(mut self) -> Self {
        self.force = true;
        self
    }

    /// Keeps the game message as it is instead of showing the new scoreboard.
    ///
    /// The message is edited unless called.
    pub fn disable_edit_message(mut self) -> Self {
        self.edit_message = false;
        self
    }

    async fn send(self) -> Result<()> {
        let client = self.client;
        let dc_id = self.inline_message_id.dc_id();
        let request = functions::messages::SetInlineGameScore {
            edit_message: self.edit_message,
            force: self.force,
            id: self.inline_message_id.0,
            user_id: client.resolve_user(&self.user_id).await?,
            score: self.score,
        };
        accepted(client.invoke_inline(dc_id, request).await?)
    }
}

into_future!(SetInlineGameScore, ());
