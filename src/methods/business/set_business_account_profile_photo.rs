use crate::Client;
use crate::methods::users::SetProfilePhoto;
use crate::types::Upload;

impl Client {
    /// Sets the profile photo of the business account behind a connection.
    ///
    /// Returns a [`SetProfilePhoto`] request that uploads the photo when awaited.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client, photo: vaegram::types::Upload<'_>) -> vaegram::Result<()> {
    /// let _ = client.set_business_account_profile_photo("business_connection_id", photo).await?;
    /// # Ok(()) }
    /// ```
    pub fn set_business_account_profile_photo<'a>(
        &'a self,
        business_connection_id: impl Into<String>,
        photo: impl Into<Upload<'a>>,
    ) -> SetProfilePhoto<'a> {
        SetProfilePhoto::new(self, Some(business_connection_id.into()), photo.into())
    }
}
