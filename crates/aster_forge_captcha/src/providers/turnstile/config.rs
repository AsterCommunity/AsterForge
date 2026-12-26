//! What a [`TurnstileProvider`](super::TurnstileProvider) is configured with: the two keys and
//! the optional product transport.

use std::fmt;
use std::time::Duration;

use aster_forge_http::HttpClient;

use crate::Result;
use crate::error::{CaptchaFieldProblem, CaptchaProviderError};

/// The deadline of the default verification client.
pub(super) const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);
/// The User-Agent of the default verification client.
pub(super) const USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

/// The configuration of a [`TurnstileProvider`](super::TurnstileProvider): the public site key,
/// the secret key and an optional product transport.
#[derive(Clone)]
pub struct TurnstileConfig {
    /// The widget's public site key.
    pub site_key: String,
    /// The siteverify secret key; shown only as redacted in `Debug`.
    pub secret_key: String,
    /// The product's transport. Its UA, redirect, proxy, TLS, timeout and observation policies
    /// take precedence over the default client; `None` builds one with a 10-second timeout.
    pub http_client: Option<HttpClient>,
}

impl fmt::Debug for TurnstileConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TurnstileConfig")
            .field("site_key", &self.site_key)
            .field("secret_key", &"<redacted>")
            .field("has_http_client", &self.http_client.is_some())
            .finish()
    }
}

/// Both keys must be non-empty and contain no whitespace (the raw value is checked: surrounding
/// whitespace is a configuration mistake, not something to trim away).
pub(super) fn validate_key(value: &str, field: &'static str) -> Result<String> {
    if value.trim().is_empty() {
        return Err(CaptchaProviderError::InvalidInput {
            field,
            problem: CaptchaFieldProblem::Empty,
        });
    }
    if value.chars().any(char::is_whitespace) {
        return Err(CaptchaProviderError::InvalidInput {
            field,
            problem: CaptchaFieldProblem::ContainsWhitespace,
        });
    }
    Ok(value.to_owned())
}
