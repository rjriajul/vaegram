use std::sync::PoisonError;

use crate::Client;
use crate::errors::Result;
use crate::plugins::{Plugin, Setup};

impl Client {
    /// Adds a plugin: a ready-made feature with its own handlers, middleware and background work. Install plugins
    /// before [`run`](Client::run), in the order their middleware should see an update; a plugin's start hook only
    /// runs when `run` starts.
    ///
    /// Fails when the plugin refuses its settings, or with `Error::InvalidArgument` when one with the same
    /// [`name`](Plugin::name) is installed already. A plugin that fails adds nothing.
    ///
    /// Beta (`plugins`): may change in any release. Available with the `plugins` feature.
    ///
    /// ```no_run
    /// use vaegram::plugins::{Plugin, Setup};
    /// use vaegram::prelude::*;
    ///
    /// struct Ping;
    ///
    /// impl Plugin for Ping {
    ///     fn name(&self) -> &str {
    ///         "ping"
    ///     }
    ///
    ///     fn install(self, setup: &mut Setup) -> Result<()> {
    ///         let mut router = Router::new();
    ///         router.on_message(filters::command("ping"), |msg| async move { msg.reply("pong").await });
    ///         setup.include_router(router).stop();
    ///         Ok(())
    ///     }
    /// }
    ///
    /// # fn f(client: &Client) -> Result<()> {
    /// client.plugin(Ping)?;
    /// # Ok(()) }
    /// ```
    pub fn plugin<P: Plugin>(&self, plugin: P) -> Result<()> {
        let name = plugin.name().to_owned();
        // Asked before `install`, which may give a handle its caller kept something to work with.
        self.0.plugins.read().unwrap_or_else(PoisonError::into_inner).refuse_repeated(&name)?;
        let mut setup = Setup::new(self.clone());
        plugin.install(&mut setup)?;
        setup.finish(name)
    }
}
