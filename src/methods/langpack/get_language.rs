use crate::Client;
use crate::errors::Result;
use crate::raw::functions;
use crate::types::Language;

impl Client {
    /// Returns information about one language of a language pack.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// let _ = client.get_language("android", "en").await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_language(&self, lang_pack: impl Into<String>, lang_code: impl Into<String>) -> Result<Language> {
        let request = functions::langpack::GetLanguage { lang_pack: lang_pack.into(), lang_code: lang_code.into() };
        Ok(Language::parse(self.invoke(&request).await?))
    }
}
