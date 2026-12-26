//! The one siteverify HTTP exchange: the form body, the bounded reply, and errors mapped where
//! they are built.

use aster_forge_http::{HttpClient, read_reqwest_body_limited};
use aster_forge_utils::net::ClientAddress;

use super::reply::{SiteVerifyReply, classify};
use crate::Result;
use crate::error::{CaptchaProviderError, CaptchaTransportError, Verdict};

/// Cloudflare's siteverify endpoint.
const SITEVERIFY_URL: &str = "https://challenges.cloudflare.com/turnstile/v0/siteverify";
/// The longest verification reply read, in bytes.
const RESPONSE_MAX_BYTES: usize = 64 * 1024;

pub(super) async fn verify_token(
    http_client: &HttpClient,
    secret_key: &str,
    token: &str,
    source: Option<ClientAddress>,
) -> Result<Verdict> {
    let body = {
        let mut form = url::form_urlencoded::Serializer::new(String::new());
        form.append_pair("secret", secret_key)
            .append_pair("response", token);
        if let Some(source) = source {
            form.append_pair("remoteip", &source.ip().to_string());
        }
        form.finish()
    };
    let response = http_client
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
    let reply: SiteVerifyReply =
        serde_json::from_slice(&body).map_err(|_ignored| CaptchaProviderError::InvalidResponse)?;
    classify(&reply)
}

const fn transport_error(kind: CaptchaTransportError) -> CaptchaProviderError {
    CaptchaProviderError::Transport(kind)
}
