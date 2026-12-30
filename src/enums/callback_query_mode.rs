/// How a bot receives callback queries from buttons in messages it sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub enum CallbackQueryMode {
    /// Always with the message, even one the bot can no longer access.
    #[default]
    Default,
    /// With an inline message id in place of a message the bot can't access.
    Auto,
    /// Always with an inline message id in place of the message.
    Inline,
}

impl CallbackQueryMode {
    pub(crate) fn write(self) -> String {
        match self {
            CallbackQueryMode::Default => "",
            CallbackQueryMode::Auto => "auto",
            CallbackQueryMode::Inline => "inline",
        }
        .into()
    }
}
