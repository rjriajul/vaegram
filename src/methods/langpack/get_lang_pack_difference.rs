use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::LangPackDifference;

impl Client {
    /// Returns the strings of a language pack that changed since `from_version`.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_lang_pack_difference("android", "en", 0).await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_lang_pack_difference(
        &self,
        lang_pack: impl Into<String>,
        lang_code: impl Into<String>,
        from_version: i32,
    ) -> Result<LangPackDifference> {
        let (lang_pack, lang_code) = (lang_pack.into(), lang_code.into());
        let request = functions::langpack::GetDifference { lang_pack, lang_code, from_version };
        Ok(LangPackDifference::parse(self.invoke(&request).await?))
    }
}
