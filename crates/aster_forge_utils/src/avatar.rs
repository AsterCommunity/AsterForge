//! Gravatar helpers.
//!
//! This module keeps the product-neutral parts of Gravatar handling: the normalized
//! email hash, the conventional URL shape used by Aster services, the default base
//! URL, validation of a configured base URL and the runtime fallback to the default.
//! Product crates still own the config key that stores the base URL (and map
//! [`UtilsError`](crate::UtilsError) where they register it), avatar source policy, upload handling,
//! route paths, cache headers, and which sizes they expose.

use md5::{Digest, Md5};

use crate::Result;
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

/// Normalizes a Gravatar base URL configuration value.
///
/// Empty values fall back to [`DEFAULT_GRAVATAR_BASE_URL`]. Non-empty values
/// must be absolute HTTP(S) base URLs without query or fragment components.
///
/// # Errors
///
/// Returns [`UtilsError::InvalidUrl`](crate::UtilsError::InvalidUrl) when the Gravatar base URL
/// is malformed or unsupported.
pub fn normalize_gravatar_base_url_config_value(value: &str) -> Result<String> {
    normalize_http_base_url(
        value,
        "gravatar_base_url",
        HttpBaseUrlOptions::optional_without_query_fragment(),
    )
    .map(|normalized| normalized.unwrap_or_else(|| DEFAULT_GRAVATAR_BASE_URL.to_string()))
}

/// Returns a normalized Gravatar base URL or [`DEFAULT_GRAVATAR_BASE_URL`].
#[must_use]
pub fn gravatar_base_url_or_default(value: Option<&str>) -> String {
    let normalized = value
        .unwrap_or(DEFAULT_GRAVATAR_BASE_URL)
        .trim()
        .trim_end_matches('/')
        .to_string();
    if normalized.is_empty() {
        DEFAULT_GRAVATAR_BASE_URL.to_string()
    } else {
        normalized
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_GRAVATAR_BASE_URL, gravatar_base_url_or_default, gravatar_hash, gravatar_url,
        normalize_gravatar_base_url_config_value,
    };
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
    fn gravatar_base_url_normalization_accepts_empty_and_http_base_urls() {
        assert_eq!(
            normalize_gravatar_base_url_config_value("  ").unwrap(),
            DEFAULT_GRAVATAR_BASE_URL
        );
        assert_eq!(
            normalize_gravatar_base_url_config_value(" https://mirror.example/avatar/ ").unwrap(),
            "https://mirror.example/avatar"
        );
        for rejected in [
            "ftp://example.com/avatar",
            "https://example.com/avatar?x=1",
            "https://example.com/avatar#frag",
        ] {
            assert!(
                matches!(
                    normalize_gravatar_base_url_config_value(rejected),
                    Err(UtilsError::InvalidUrl {
                        field: "gravatar_base_url",
                        ..
                    })
                ),
                "{rejected} should be rejected as an invalid value"
            );
        }
    }

    #[test]
    fn gravatar_base_url_reader_defaults_blank_values() {
        assert_eq!(
            gravatar_base_url_or_default(None),
            DEFAULT_GRAVATAR_BASE_URL
        );
        assert_eq!(
            gravatar_base_url_or_default(Some("   ")),
            DEFAULT_GRAVATAR_BASE_URL
        );
        assert_eq!(
            gravatar_base_url_or_default(Some("https://mirror.example/avatar/")),
            "https://mirror.example/avatar"
        );
    }
}
