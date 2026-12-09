//! Reading provider replies: the one place a provider's error reply becomes a failure, and the
//! one classification of a buffered-transport failure.

use aster_forge_http::{
    BufferedHttpError, HttpTransportError, ResponseBodyError, read_reqwest_body_limited,
};
use reqwest::header::{self, HeaderMap};
use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::provider::ExternalAuthProviderConfig;
use crate::{OAuth2ErrorCode, ProviderFailure, ProviderProblem, ProviderReply, ProviderStep};

/// The most a driver reads of one provider reply.
pub(super) const RESPONSE_MAX_BYTES: usize = 1024 * 1024;

/// How one provider reads its error replies: the problem a reply reports. Each built-in driver
/// passes its own; the generic `OAuth2` and OIDC drivers pass [`rfc_problem`]. Applied only in
/// [`Replies::failure`], where the failure is built, so a failure is never reinterpreted later.
pub(super) type ReplyRules = fn(&ErrorReply<'_>) -> ProviderProblem;

/// A provider's error reply before it is classified. No `Debug`: it holds provider text.
pub(super) struct ErrorReply<'a> {
    /// The driver's provider configuration (Google reads whether it has a client secret).
    #[cfg_attr(
        not(feature = "google"),
        expect(
            dead_code,
            reason = "only Google's rules read the provider configuration"
        )
    )]
    pub(super) provider: &'a ExternalAuthProviderConfig,
    /// The HTTP status of a non-success reply; `None` for an error document sent with a 2xx
    /// status.
    pub(super) status: Option<u16>,
    /// The reply's error code, trimmed and not empty.
    pub(super) error: Option<&'a str>,
    /// The headers of a non-success reply (`WWW-Authenticate`, rate-limit headers); empty for an
    /// error document sent with a 2xx status.
    pub(super) headers: &'a HeaderMap,
}

impl ErrorReply<'_> {
    /// The reply with `error_code`: [`ProviderProblem::Status`] for a non-success status,
    /// [`ProviderProblem::Refused`] for an error document sent with a 2xx status.
    pub(super) const fn with_code(&self, error_code: Option<OAuth2ErrorCode>) -> ProviderProblem {
        match self.status {
            Some(status) => ProviderProblem::Status { status, error_code },
            None => ProviderProblem::Refused { error_code },
        }
    }

    /// The provider's own `code` for a wrong client configuration, from its driver's fixed set.
    #[cfg(any(
        feature = "github",
        feature = "google",
        feature = "microsoft",
        feature = "qq"
    ))]
    pub(super) const fn misconfigured(&self, code: Option<&'static str>) -> ProviderProblem {
        ProviderProblem::Misconfigured {
            status: self.status,
            code,
        }
    }
}

/// The reply read by RFC 6749 (section 5.2) and RFC 6750 (section 3.1) alone. A resource
/// server's `WWW-Authenticate` challenge carries the RFC 6750 code (`invalid_request`,
/// `invalid_token`, `insufficient_scope`) and decides before the body's `error`; any other value
/// in the challenge leaves the body's code.
pub(super) fn rfc_problem(reply: &ErrorReply<'_>) -> ProviderProblem {
    let challenged = reply
        .headers
        .get_all(header::WWW_AUTHENTICATE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(challenge_errors)
        .map(OAuth2ErrorCode::parse)
        .find(|code| {
            matches!(
                code,
                OAuth2ErrorCode::InvalidRequest
                    | OAuth2ErrorCode::InvalidToken
                    | OAuth2ErrorCode::InsufficientScope
            )
        });
    reply.with_code(challenged.or_else(|| reply.error.map(OAuth2ErrorCode::parse)))
}

/// A driver's provider configuration with its reply rules.
#[derive(Clone, Copy)]
pub(super) struct Replies<'a> {
    provider: &'a ExternalAuthProviderConfig,
    rules: ReplyRules,
}

impl<'a> Replies<'a> {
    pub(super) const fn new(provider: &'a ExternalAuthProviderConfig, rules: ReplyRules) -> Self {
        Self { provider, rules }
    }

    /// The one place a provider's error reply becomes a failure: the provider's rules decide the
    /// problem, and the reply's text is kept for [`ProviderFailure::reply`] only.
    pub(super) fn failure(
        self,
        step: ProviderStep,
        status: Option<u16>,
        error: Option<&str>,
        description: Option<&str>,
        headers: &HeaderMap,
    ) -> ProviderFailure {
        let reply = ErrorReply {
            provider: self.provider,
            status,
            error: error.map(str::trim).filter(|error| !error.is_empty()),
            headers,
        };
        let www_authenticate = headers
            .get(header::WWW_AUTHENTICATE)
            .and_then(|value| value.to_str().ok());
        ProviderFailure::new(step, (self.rules)(&reply)).with_reply(ProviderReply::new(
            reply.error,
            description,
            www_authenticate,
        ))
    }

    /// The failure for a non-success response. A body that is too long or not an error document
    /// has no code. A body that is cut short is a request that did not complete: the missing
    /// part could have named the code.
    pub(super) async fn error_status(
        self,
        response: reqwest::Response,
        step: ProviderStep,
    ) -> ProviderFailure {
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let document = match read_reqwest_body_limited(response, RESPONSE_MAX_BYTES).await {
            Ok(body) => serde_json::from_slice::<ErrorDocument>(&body).ok(),
            // Over the limit, the status still says what happened.
            Err(ResponseBodyError::TooLarge { .. }) => None,
            Err(error) => {
                let error = BufferedHttpError::from(error);
                return ProviderFailure::new(step, transport_problem(&error)).with_raw(error);
            }
        };
        let document = document.as_ref();
        self.failure(
            step,
            Some(status),
            document.and_then(|body| body.error.as_deref()),
            document.and_then(|body| body.error_description.as_deref()),
            &headers,
        )
    }

    /// The body of the token endpoint's reply, or the failure it reports: an error status, or an
    /// error document sent with a success status (GitHub answers a used code with HTTP 200).
    pub(super) async fn token_reply(
        self,
        response: reqwest::Response,
    ) -> Result<Vec<u8>, ProviderFailure> {
        if !response.status().is_success() {
            return Err(self
                .error_status(response, ProviderStep::TokenExchange)
                .await);
        }
        let body = read_body(response, ProviderStep::TokenExchange).await?;
        if let Ok(ErrorDocument {
            access_token: None,
            error: Some(error),
            error_description,
        }) = serde_json::from_slice(&body)
            && !error.trim().is_empty()
        {
            return Err(self.failure(
                ProviderStep::TokenExchange,
                None,
                Some(&error),
                error_description.as_deref(),
                // A challenge belongs to an error status, not to a 2xx reply.
                &HeaderMap::new(),
            ));
        }
        Ok(body)
    }
}

/// An `OAuth2` error document (RFC 6749 section 5.2). No `Debug`: it holds provider text.
#[derive(Deserialize)]
struct ErrorDocument {
    /// Present in a token response, so the document is not an error.
    #[serde(default)]
    access_token: Option<IgnoredAny>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

/// A request that did not complete. The transport error is kept for [`ProviderFailure::raw`]
/// without its URL, which can carry a token.
pub(super) fn request_failed(step: ProviderStep, error: reqwest::Error) -> ProviderFailure {
    ProviderFailure::new(step, ProviderProblem::Request).with_raw(HttpTransportError::from(error))
}

/// The values of the `error` parameters of a `WWW-Authenticate` value (RFC 6750 section 3), in
/// order. Commas and text inside quoted values do not split or count.
fn challenge_errors(value: &str) -> impl Iterator<Item = &str> {
    let (mut quoted, mut escaped) = (false, false);
    value
        .split(move |ch| {
            let separator = ch == ',' && !quoted;
            if ch == '"' && !escaped {
                quoted = !quoted;
            }
            escaped = ch == '\\' && quoted && !escaped;
            separator
        })
        .filter_map(|parameter| parameter.split_once('='))
        .filter(|(name, _)| {
            // The first parameter of a challenge follows its scheme: `Bearer error=...`.
            name.split_whitespace()
                .next_back()
                .is_some_and(|name| name.eq_ignore_ascii_case("error"))
        })
        .map(|(_, value)| value.trim().trim_matches('"'))
}

/// The body of a success response.
pub(super) async fn read_body(
    response: reqwest::Response,
    step: ProviderStep,
) -> Result<Vec<u8>, ProviderFailure> {
    read_reqwest_body_limited(response, RESPONSE_MAX_BYTES)
        .await
        .map_err(|error| {
            let error = BufferedHttpError::from(error);
            ProviderFailure::new(step, transport_problem(&error)).with_raw(error)
        })
}

/// The one classification of a buffered-transport failure: a response over the driver's read
/// limit is an invalid response; a request that did not complete (connection, TLS, timeout, an
/// interrupted body) is a request failure.
pub(super) fn transport_problem(error: &BufferedHttpError) -> ProviderProblem {
    match error {
        BufferedHttpError::ResponseTooLarge { .. } => ProviderProblem::InvalidResponse,
        BufferedHttpError::Transport(_) | BufferedHttpError::ResponseBody(_) => {
            ProviderProblem::Request
        }
    }
}
