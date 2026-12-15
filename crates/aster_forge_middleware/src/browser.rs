//! A request as Forge's browser session transport reads it ([`BrowserRequest`]): its method,
//! every `Cookie` header, the [`RequestOrigin`] the client-address middleware resolved, and the
//! `Origin`, `Referer`, `Sec-Fetch-Site`,
//! [`CSRF_HEADER`](aster_forge_auth::browser::CSRF_HEADER) and `Authorization` headers. A product
//! builds [`BrowserHeaders`] from its framework's request in one call and passes
//! [`BrowserHeaders::request`] on; it reads none of these headers itself (#826).
//!
//! ```ignore
//! let headers = BrowserHeaders::from_actix(&req)?; // or `from_axum(&parts)`
//! let live = browser.authenticate(&headers.request()).await?;
//! ```

use aster_forge_auth::browser::BrowserRequest;
use aster_forge_utils::url::RequestOrigin;

#[cfg(feature = "actix")]
mod actix;
#[cfg(feature = "axum")]
mod axum;
#[cfg(test)]
mod tests;

/// What a header that is not UTF-8 reads as: never a valid value.
const NOT_UTF8: &str = "\u{fffd}";

/// The `Sec-Fetch-Site` header.
const SEC_FETCH_SITE: &str = "sec-fetch-site";

/// One request's headers for the browser session transport, borrowed from the request, with the
/// [`RequestOrigin`] its client-address middleware stored. Built by `from_actix` (feature
/// `actix`) or `from_axum` (feature `axum`).
#[derive(Debug)]
pub struct BrowserHeaders<'a> {
    method: &'a str,
    cookies: Vec<&'a str>,
    request_origin: RequestOrigin,
    origin: Option<&'a str>,
    referer: Option<&'a str>,
    sec_fetch_site: Option<&'a str>,
    csrf_token: Option<&'a str>,
    authorization: Option<&'a str>,
}

impl BrowserHeaders<'_> {
    /// The request as [`aster_forge_auth::browser::BrowserSessions`] takes it.
    #[must_use]
    pub fn request(&self) -> BrowserRequest<'_> {
        BrowserRequest {
            method: self.method,
            cookie_headers: &self.cookies,
            request_origin: &self.request_origin,
            origin: self.origin,
            referer: self.referer,
            sec_fetch_site: self.sec_fetch_site,
            csrf_token: self.csrf_token,
            authorization: self.authorization,
        }
    }
}

/// The request carries no [`RequestOrigin`]: the client-address middleware
/// (`client_ip::actix::ClientAddressMiddleware` or `client_ip::axum::client_address`) is not
/// installed in front of the route. A wiring bug: answer `500`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "the request has no RequestOrigin: the client-address middleware (ClientAddressMiddleware or \
client_address) is not installed"
)]
pub struct MissingRequestOrigin;

/// A header value as the transport reads it: the value, or [`NOT_UTF8`] when it is not UTF-8.
fn utf8_or_invalid(value: Result<&str, impl Sized>) -> &str {
    value.unwrap_or(NOT_UTF8)
}
