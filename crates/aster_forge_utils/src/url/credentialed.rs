//! A connection URL that may carry credentials: the one shape of every database, cache and
//! broker endpoint Forge connects to (#626).

use super::{invalid, url_with_credentials};
use crate::Result;

/// Where to connect: a complete URL, or a base URL plus raw credentials that Forge
/// percent-encodes into it.
///
/// The configuration shape of `[database] url`, `[cache] endpoint` and `[config_sync] endpoint`:
///
/// ```toml
/// url = "postgres://user:pass@db.internal/app"   # a complete URL, credentials percent-encoded
/// url = { base_url = "postgres://db.internal:5432/app", username = "RAW", password = "RAW" }
/// ```
///
/// Credentials never leave it by accident: `Debug` prints only the variant, there is no
/// `Display`, and serialization writes the base URL but neither the username nor the password.
/// [`Self::resolve`] is the one way to the URL with credentials, for the connection itself.
#[derive(Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
#[cfg_attr(feature = "serde", serde(untagged))]
pub enum CredentialedUrl {
    /// A complete URL, credentials (if any) already percent-encoded in it.
    Url(String),
    /// A base URL without userinfo, plus raw credentials. `username = None` with a password is
    /// the password-only form (Redis without ACL users).
    Credentials {
        /// Absolute URL without username or password.
        base_url: String,
        /// Raw username, not percent-encoded.
        #[cfg_attr(feature = "serde", serde(default, skip_serializing))]
        username: Option<String>,
        /// Raw password, not percent-encoded.
        #[cfg_attr(feature = "serde", serde(default, skip_serializing))]
        password: Option<String>,
    },
}

impl CredentialedUrl {
    /// The complete URL, when this is one.
    #[must_use]
    pub fn as_url(&self) -> Option<&str> {
        match self {
            Self::Url(url) => Some(url),
            Self::Credentials { .. } => None,
        }
    }

    /// Whether no URL is configured: the URL, or the base URL, is empty or whitespace. Every
    /// consumer refuses a blank URL at startup ([`Self::resolve`] does).
    #[must_use]
    pub fn is_blank(&self) -> bool {
        match self {
            Self::Url(url) => url.trim().is_empty(),
            Self::Credentials { base_url, .. } => base_url.trim().is_empty(),
        }
    }

    /// The URL to connect to: the complete URL, or the base URL with the raw credentials
    /// percent-encoded into it (see [`url_with_credentials`]). Surrounding whitespace is
    /// trimmed.
    ///
    /// The result carries the credentials: pass it to the driver and nowhere else (not to logs,
    /// errors or health details).
    ///
    /// # Errors
    ///
    /// [`UtilsError::InvalidUrl`](crate::UtilsError::InvalidUrl) naming `field` (the
    /// configuration key, e.g. `"database.url"`) when the URL is blank, or the base URL and the
    /// credentials do not combine. The error never contains the URL or the credentials.
    pub fn resolve(&self, field: &'static str) -> Result<String> {
        if self.is_blank() {
            return Err(invalid(field, super::UrlProblem::Empty));
        }
        match self {
            Self::Url(url) => Ok(url.trim().to_owned()),
            Self::Credentials {
                base_url,
                username,
                password,
            } => url_with_credentials(
                base_url.trim(),
                username.as_deref(),
                password.as_deref(),
                field,
            )
            .map(String::from),
        }
    }
}

/// No URL: a configuration that names none. Every consumer refuses it at startup.
impl Default for CredentialedUrl {
    fn default() -> Self {
        Self::Url(String::new())
    }
}

impl From<String> for CredentialedUrl {
    fn from(url: String) -> Self {
        Self::Url(url)
    }
}

impl From<&str> for CredentialedUrl {
    fn from(url: &str) -> Self {
        Self::Url(url.to_owned())
    }
}

impl std::fmt::Debug for CredentialedUrl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // A complete URL carries credentials too: neither variant prints its contents.
        match self {
            Self::Url(_) => formatter.write_str("CredentialedUrl::Url(<redacted>)"),
            Self::Credentials { .. } => {
                formatter.write_str("CredentialedUrl::Credentials(<redacted>)")
            }
        }
    }
}

#[cfg(test)]
mod tests;
