use crate::Client;
use crate::enums::BaseTheme;
use crate::errors::Result;
use crate::methods::accepted;
use crate::raw::{base, functions};
use crate::types::{THEME_FORMAT, Theme};

/// Request built by [`Client::install_theme`].
#[must_use = "a request does nothing until it is awaited"]
pub struct InstallTheme<'a> {
    client: &'a Client,
    theme: base::InputTheme,
    dark: bool,
    base_theme: Option<BaseTheme>,
}

impl Client {
    /// Installs a theme on the account.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client, theme: &vaegram::types::Theme) -> vaegram::Result<()> {
    /// let _ = client.install_theme(theme).await?;
    /// # Ok(()) }
    /// ```
    pub fn install_theme(&self, theme: &Theme) -> InstallTheme<'_> {
        InstallTheme { client: self, theme: theme.write(), dark: false, base_theme: None }
    }
}

impl InstallTheme<'_> {
    /// Installs the theme for dark mode.
    /// Off unless called.
    pub fn dark(mut self) -> Self {
        self.dark = true;
        self
    }

    /// Sets the built-in theme the installed one builds on.
    /// Without it the field is left out of the request.
    pub fn base_theme(mut self, base_theme: BaseTheme) -> Self {
        self.base_theme = Some(base_theme);
        self
    }

    async fn send(self) -> Result<()> {
        let request = functions::account::InstallTheme {
            dark: self.dark,
            theme: Some(self.theme),
            format: Some(THEME_FORMAT.into()),
            base_theme: self.base_theme.map(BaseTheme::write),
        };
        accepted(self.client.invoke(&request).await?)
    }
}

into_future!(InstallTheme, ());
