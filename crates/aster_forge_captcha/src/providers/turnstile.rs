//! The built-in Cloudflare Turnstile token verifier (`siteverify`).
//!
//! [`TurnstileProvider`] holds the two keys and the transport; the HTTP exchange and the reply
//! classification live in the private submodules beside this file.

mod config;
mod reply;
mod siteverify;

use std::fmt;

use aster_forge_http::HttpClient;
use aster_forge_utils::net::ClientAddress;

use crate::Result;
use crate::driver::TokenVerifier;
use crate::error::{CaptchaProviderError, Verdict};
use crate::kind::CaptchaKind;

pub use config::TurnstileConfig;

/// Cloudflare Turnstile token verification.
pub struct TurnstileProvider {
    site_key: String,
    secret_key: String,
    http_client: HttpClient,
}

impl fmt::Debug for TurnstileProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TurnstileProvider")
            .field("site_key", &self.site_key)
            .field("secret_key", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl TurnstileProvider {
    /// A verifier for `config`: both keys must be non-empty and contain no whitespace, and the
    /// build must have a TLS backend in `aster_forge_http` (the endpoint is fixed `https://`,
    /// injected client or not).
    ///
    /// # Errors
    ///
    /// [`CaptchaProviderError::InvalidInput`] for a blank or whitespace-containing key,
    /// [`CaptchaProviderError::Tls`] when no TLS backend is compiled into `aster_forge_http`,
    /// [`CaptchaProviderError::HttpClient`] when the default client cannot be built.
    pub fn new(config: TurnstileConfig) -> Result<Self> {
        let site_key = config::validate_key(&config.site_key, "site_key")?;
        let secret_key = config::validate_key(&config.secret_key, "secret_key")?;
        // The endpoint is fixed `https://`: without a TLS backend the provider cannot work,
        // whether the client is injected or built here.
        aster_forge_http::require_tls("a Turnstile verification endpoint")
            .map_err(CaptchaProviderError::Tls)?;
        let http_client = if let Some(client) = config.http_client {
            client
        } else {
            HttpClient::builder()
                .timeout(config::VERIFY_TIMEOUT)
                .user_agent(config::USER_AGENT)
                .build()
                .map_err(CaptchaProviderError::HttpClient)?
        };
        Ok(Self {
            site_key,
            secret_key,
            http_client,
        })
    }
}

#[async_trait::async_trait]
impl TokenVerifier for TurnstileProvider {
    fn kind(&self) -> CaptchaKind {
        CaptchaKind::Turnstile
    }

    fn site_key(&self) -> &str {
        &self.site_key
    }

    async fn verify(&self, token: &str, source: Option<ClientAddress>) -> Result<Verdict> {
        let verdict =
            siteverify::verify_token(&self.http_client, &self.secret_key, token, source).await?;
        aster_forge_logging::debug!(
            provider_kind = "turnstile",
            outcome = match verdict {
                Verdict::Accepted => "accepted",
                Verdict::Rejected => "rejected",
            },
            "captcha provider step finished"
        );
        Ok(verdict)
    }
}
