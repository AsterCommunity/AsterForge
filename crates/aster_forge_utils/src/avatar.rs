//! Gravatar helpers.
//!
//! This module keeps the product-neutral parts of Gravatar handling: the normalized
//! email hash, the conventional URL shape used by Aster services, the default base
//! URL and the base URL setting ([`GravatarBaseUrl`]).
//! Product crates still own the config key that stores the base URL, avatar source policy,
//! upload handling, route paths, cache headers, and which sizes they expose.

use md5::{Digest, Md5};

use crate::UtilsError;
use crate::url::{HttpBaseUrlOptions, normalize_http_base_url};

/// Default Gravatar base URL used by Aster services.
pub const DEFAULT_GRAVATAR_BASE_URL: &str = "https://www.gravatar.com/avatar";

/// Returns the lowercase MD5 hash used by Gravatar for `email`.
#[must_use]
pub fn gravatar_hash(email: &str) -> String {
    let normalized = email.trim().to_lowercase();
    let mut hasher = Md5::new();
    hasher.update(normalized.as_bytes());
    hex_lower(&hasher.finalize())
}

/// Builds a Gravatar URL with Aster's default public query parameters.
#[must_use]
pub fn gravatar_url(email: &str, size: u32, base_url: &str) -> String {
    let hash = gravatar_hash(email);
    let base = base_url.trim_end_matches('/');
    format!("{base}/{hash}?d=identicon&s={size}&r=g")
}

/// The Gravatar base URL setting: an absolute HTTP(S) base URL without query or fragment, stored
/// without a trailing slash. An empty value is [`DEFAULT_GRAVATAR_BASE_URL`], which is also the
/// default.
///
/// A product declares it as an `aster_forge_config::system::ConfigKey<GravatarBaseUrl>`, which checks a
/// saved value and reads the stored one; the stored form is the one the earlier normalizer wrote,
/// so existing rows parse as they are.
///
/// ```
/// use aster_forge_utils::avatar::{DEFAULT_GRAVATAR_BASE_URL, GravatarBaseUrl};
///
/// let url: GravatarBaseUrl = " https://mirror.example/avatar/ ".parse()?;
/// assert_eq!(url.as_str(), "https://mirror.example/avatar");
/// assert_eq!("".parse::<GravatarBaseUrl>()?.as_str(), DEFAULT_GRAVATAR_BASE_URL);
/// assert!("https://mirror.example/avatar?x=1".parse::<GravatarBaseUrl>().is_err());
/// # Ok::<(), aster_forge_utils::UtilsError>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GravatarBaseUrl(String);

impl GravatarBaseUrl {
    /// The base URL, as it is stored.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for GravatarBaseUrl {
    fn default() -> Self {
        Self(DEFAULT_GRAVATAR_BASE_URL.to_owned())
    }
}

impl std::str::FromStr for GravatarBaseUrl {
    type Err = UtilsError;

    /// # Errors
    ///
    /// Returns [`UtilsError::InvalidUrl`] when the base URL is malformed or unsupported.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        normalize_http_base_url(
            value,
            "gravatar_base_url",
            HttpBaseUrlOptions::optional_without_query_fragment(),
        )
        .map(|normalized| normalized.map_or_else(Self::default, Self))
    }
}

impl std::fmt::Display for GravatarBaseUrl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    LowerHexBytes(bytes).to_string()
}

/// Renders bytes as lowercase hexadecimal, two digits per byte.
struct LowerHexBytes<'a>(&'a [u8]);

impl std::fmt::Display for LowerHexBytes<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0
            .iter()
            .try_for_each(|byte| write!(formatter, "{byte:02x}"))
    }
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_GRAVATAR_BASE_URL, GravatarBaseUrl, gravatar_hash, gravatar_url};
    use crate::UtilsError;

    #[test]
    fn gravatar_hash_trims_and_lowercases_email() {
        assert_eq!(
            gravatar_hash("  MyEmailAddress@example.com "),
            "0bc83cb571cd1c50ba6f3e8a78ef1346"
        );
    }

    #[test]
    fn gravatar_url_uses_default_query_parameters_and_trims_base_slashes() {
        assert_eq!(
            gravatar_url("user@example.com", 512, "https://www.gravatar.com/avatar"),
            "https://www.gravatar.com/avatar/b58996c504c5638798eb6b511e6f49af?d=identicon&s=512&r=g"
        );
        assert_eq!(
            gravatar_url("user@example.com", 1024, "https://mirror.example/avatar/"),
            "https://mirror.example/avatar/b58996c504c5638798eb6b511e6f49af?d=identicon&s=1024&r=g"
        );
    }

    #[test]
    fn gravatar_base_url_accepts_empty_and_http_base_urls() {
        let stored = |value: &str| value.parse::<GravatarBaseUrl>().unwrap().to_string();
        assert_eq!(stored("  "), DEFAULT_GRAVATAR_BASE_URL);
        assert_eq!(
            stored(" https://mirror.example/avatar/ "),
            "https://mirror.example/avatar"
        );
        assert_eq!(
            GravatarBaseUrl::default().as_str(),
            DEFAULT_GRAVATAR_BASE_URL
        );
        // The stored form parses back unchanged, so an existing row is never rewritten.
        for value in [DEFAULT_GRAVATAR_BASE_URL, "https://mirror.example/avatar"] {
            assert_eq!(stored(value), value);
        }
        for rejected in [
            "ftp://example.com/avatar",
            "https://example.com/avatar?x=1",
            "https://example.com/avatar#frag",
        ] {
            assert!(
                matches!(
                    rejected.parse::<GravatarBaseUrl>(),
                    Err(UtilsError::InvalidUrl {
                        field: "gravatar_base_url",
                        ..
                    })
                ),
                "{rejected} should be rejected as an invalid value"
            );
        }
    }
}
