//! The built-in Cloudflare Turnstile token verifier (`siteverify`).

use std::fmt;
use std::time::Duration;

use aster_forge_http::{HttpClient, read_reqwest_body_limited};
use aster_forge_utils::net::ClientAddress;

use crate::Result;
use crate::error::{
    CaptchaFieldProblem, CaptchaProviderError, CaptchaRefusalReason, CaptchaTransportError, Verdict,
};
use crate::kind::CaptchaKind;
use crate::provider::TokenVerifier;

/// Cloudflare's siteverify endpoint.
const SITEVERIFY_URL: &str = "https://challenges.cloudflare.com/turnstile/v0/siteverify";
/// The longest verification reply read, in bytes.
const RESPONSE_MAX_BYTES: usize = 64 * 1024;
/// The deadline of the default verification client.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);
/// The User-Agent of the default verification client.
const USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

/// The configuration of a [`TurnstileProvider`]: the public site key, the secret key and an
/// optional product transport.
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
        let site_key = validate_key(&config.site_key, "site_key")?;
        let secret_key = validate_key(&config.secret_key, "secret_key")?;
        // The endpoint is fixed `https://`: without a TLS backend the provider cannot work,
        // whether the client is injected or built here.
        aster_forge_http::require_tls("a Turnstile verification endpoint")
            .map_err(CaptchaProviderError::Tls)?;
        let http_client = if let Some(client) = config.http_client {
            client
        } else {
            HttpClient::builder()
                .timeout(VERIFY_TIMEOUT)
                .user_agent(USER_AGENT)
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

fn validate_key(value: &str, field: &'static str) -> Result<String> {
    if value.trim().is_empty() {
        return Err(CaptchaProviderError::InvalidInput {
            field,
            problem: CaptchaFieldProblem::Empty,
        });
    }
    // Check the raw value: surrounding whitespace is a configuration mistake too, not something
    // to trim away silently.
    if value.chars().any(char::is_whitespace) {
        return Err(CaptchaProviderError::InvalidInput {
            field,
            problem: CaptchaFieldProblem::ContainsWhitespace,
        });
    }
    Ok(value.to_owned())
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
        let body = {
            let mut form = url::form_urlencoded::Serializer::new(String::new());
            form.append_pair("secret", &self.secret_key)
                .append_pair("response", token);
            if let Some(source) = source {
                form.append_pair("remoteip", &source.ip().to_string());
            }
            form.finish()
        };
        let response = self
            .http_client
            .post(SITEVERIFY_URL)
            .header("Accept", "application/json")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|error| {
                transport_error(CaptchaTransportError::from(
                    aster_forge_http::HttpTransportError::from(error),
                ))
            })?;
        let status = response.status();
        let body = read_reqwest_body_limited(response, RESPONSE_MAX_BYTES)
            .await
            .map_err(|error| match error {
                aster_forge_http::ResponseBodyError::TooLarge { limit } => {
                    CaptchaProviderError::ResponseTooLarge { limit }
                }
                aster_forge_http::ResponseBodyError::Read(error) => {
                    transport_error(CaptchaTransportError::from(error))
                }
            })?;
        if !status.is_success() {
            return Err(CaptchaProviderError::HttpStatus {
                status: status.as_u16(),
            });
        }
        let reply: SiteVerifyReply = serde_json::from_slice(&body)
            .map_err(|_ignored| CaptchaProviderError::InvalidResponse)?;
        let verdict = classify(&reply)?;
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

const fn transport_error(kind: CaptchaTransportError) -> CaptchaProviderError {
    CaptchaProviderError::Transport(kind)
}

/// The subset of Cloudflare's siteverify reply the driver reads. No `Debug`: the reply is the
/// provider's own JSON.
#[derive(serde::Deserialize)]
struct SiteVerifyReply {
    success: bool,
    #[serde(default, rename = "error-codes")]
    error_codes: Vec<String>,
}

/// Turns the reply into a verdict: a token Cloudflare judged invalid is `Rejected`, while a
/// provider-side failure (its own error, a bad or missing secret, a malformed request) is a
/// `CaptchaProviderError`, so the kernel answers `Unavailable` instead of blaming the user.
fn classify(reply: &SiteVerifyReply) -> Result<Verdict> {
    if let Some(reason) = reply
        .error_codes
        .iter()
        .find_map(|code| provider_refusal(code))
    {
        return Err(CaptchaProviderError::ProviderRefused { reason });
    }
    Ok(if reply.success {
        Verdict::Accepted
    } else {
        Verdict::Rejected
    })
}

fn provider_refusal(code: &str) -> Option<CaptchaRefusalReason> {
    match code {
        "internal-error" => Some(CaptchaRefusalReason::InternalError),
        "invalid-input-secret" => Some(CaptchaRefusalReason::InvalidSecret),
        "missing-input-secret" => Some(CaptchaRefusalReason::MissingSecret),
        "bad-request" => Some(CaptchaRefusalReason::BadRequest),
        "sitekey-secret-mismatch" => Some(CaptchaRefusalReason::SecretMismatch),
        "missing-input-response" | "invalid-input-response" | "timeout-or-duplicate" => None,
        _ => Some(CaptchaRefusalReason::Unknown),
    }
}
