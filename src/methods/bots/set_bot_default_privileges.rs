use crate::Client;
use crate::errors::Result;
use crate::methods::accepted;
use crate::raw::functions;
use crate::types::ChatPrivileges;

impl Client {
    /// Sets the default administrator privileges the bot requests when added to a group.
    ///
    /// With `for_channels` it sets the ones for channels instead.
    ///
    /// ```no_run
    /// # async fn f(
    /// #     client: &vaegram::Client,
    /// #     privileges: &vaegram::types::ChatPrivileges,
    /// # ) -> vaegram::Result<()> {
    /// client.set_bot_default_privileges(privileges, true).await?;
    /// # Ok(()) }
    /// ```
    pub async fn set_bot_default_privileges(&self, privileges: &ChatPrivileges, for_channels: bool) -> Result<()> {
        let admin_rights = privileges.write();
        let ok = if for_channels {
            self.invoke(&functions::bots::SetBotBroadcastDefaultAdminRights { admin_rights }).await?
        } else {
            self.invoke(&functions::bots::SetBotGroupDefaultAdminRights { admin_rights }).await?
        };
        accepted(ok)
    }
}
