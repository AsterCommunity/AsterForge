//! Reading provider replies: the one classification every driver's failures go through.

use aster_forge_http::{
    BufferedHttpError, HttpTransportError, ResponseBodyError, read_reqwest_body_limited,
};
use reqwest::header;
use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::{OAuth2ErrorCode, ProviderFailure, ProviderProblem, ProviderReply, ProviderStep};

/// The most a driver reads of one provider reply.
pub(super) const RESPONSE_MAX_BYTES: usize = 1024 * 1024;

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

/// The failure for a non-success response: its status, the `OAuth2` error code of its body, and
/// the body's and `WWW-Authenticate`'s text for [`ProviderFailure::reply`]. A body that is too
/// long or not an error document has no code. A body that is cut short is a request that did not
/// complete: the missing part could have named the code.
pub(super) async fn error_status(
    response: reqwest::Response,
    step: ProviderStep,
) -> ProviderFailure {
    let status = response.status().as_u16();
    let www_authenticate = response
        .headers()
        .get(header::WWW_AUTHENTICATE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let insufficient_scope = response
        .headers()
        .get_all(header::WWW_AUTHENTICATE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(challenges_insufficient_scope);
    let document = match read_reqwest_body_limited(response, RESPONSE_MAX_BYTES).await {
        Ok(body) => serde_json::from_slice::<ErrorDocument>(&body).ok(),
        Err(ResponseBodyError::TooLarge { .. }) => None,
        Err(ResponseBodyError::Read(error)) => {
            return ProviderFailure::new(step, ProviderProblem::Request).with_raw(error);
        }
    };
    let error = document
        .as_ref()
        .and_then(|body| body.error.as_deref())
        .filter(|error| !error.trim().is_empty());
    let description = document
        .as_ref()
        .and_then(|body| body.error_description.as_deref());
    ProviderFailure::new(
        step,
        ProviderProblem::Status {
            status,
            error_code: if insufficient_scope {
                Some(OAuth2ErrorCode::InsufficientScope)
            } else {
                error.map(OAuth2ErrorCode::parse)
            },
        },
    )
    .with_reply(ProviderReply::new(
        error,
        description,
        www_authenticate.as_deref(),
    ))
}

/// Whether a `WWW-Authenticate` value has the parameter `error="insufficient_scope"` (RFC 6750
/// section 3). Commas and text inside quoted values do not count.
fn challenges_insufficient_scope(value: &str) -> bool {
    let (mut quoted, mut escaped) = (false, false);
    value
        .split(|ch| {
            let separator = ch == ',' && !quoted;
            if ch == '"' && !escaped {
                quoted = !quoted;
            }
            escaped = ch == '\\' && quoted && !escaped;
            separator
        })
        .filter_map(|parameter| parameter.split_once('='))
        .any(|(name, value)| {
            // The first parameter of a challenge follows its scheme: `Bearer error=...`.
            name.split_whitespace()
                .next_back()
                .is_some_and(|name| name.eq_ignore_ascii_case("error"))
                && value.trim().trim_matches('"') == "insufficient_scope"
        })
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

/// The body of the token endpoint's reply, or the failure it reports: an error status, or an
/// error document sent with a success status (GitHub answers a used code with HTTP 200).
pub(super) async fn read_token_reply(
    response: reqwest::Response,
) -> Result<Vec<u8>, ProviderFailure> {
    if !response.status().is_success() {
        return Err(error_status(response, ProviderStep::TokenExchange).await);
    }
    let body = read_body(response, ProviderStep::TokenExchange).await?;
    if let Ok(ErrorDocument {
        access_token: None,
        error: Some(error),
        error_description,
    }) = serde_json::from_slice(&body)
        && !error.trim().is_empty()
    {
        return Err(ProviderFailure::new(
            ProviderStep::TokenExchange,
            ProviderProblem::Refused {
                error_code: Some(OAuth2ErrorCode::parse(&error)),
            },
        )
        .with_reply(ProviderReply::new(
            Some(&error),
            error_description.as_deref(),
            None,
        )));
    }
    Ok(body)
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
