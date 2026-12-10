//! Actix request/cookie adapter for the shared CSRF core.
use crate::csrf::{CsrfTokenNames, RequestSourcePolicy, Result, ensure_request_source};
use actix_web::{HttpRequest, http::header};

/// Ensures an Actix request carries matching CSRF cookie and header values under `names`
/// ([`CsrfTokenNames::default`] for the default `aster_csrf` / `X-CSRF-Token`). Middleware on a
/// `ServiceRequest` passes `req.request()`.
///
/// The check only compares the double-submit values. Product middleware decides when to call it,
/// usually for unsafe methods ([`is_unsafe_method`](crate::csrf::is_unsafe_method)) authenticated
/// by cookies, after [`ensure_request_source_allowed`].
///
/// # Errors
///
/// Returns [`CsrfError`](crate::csrf::CsrfError) when the configured cookie or header is missing,
/// empty, or does not match.
pub fn ensure_double_submit_token(req: &HttpRequest, names: &CsrfTokenNames) -> Result<()> {
    let cookie = req.cookie_0_18(names.cookie_name());
    crate::csrf::ensure_token_values(
        cookie.as_ref().map(actix_web::cookie_0_18::Cookie::value),
        req.headers()
            .get(names.header_name_str())
            .and_then(|value| value.to_str().ok()),
    )
}

/// Validates the source headers of an Actix request against `policy` ([`RequestSourcePolicy`]),
/// like the Axum adapter. Under [`OwnOrigin::RequestHost`](crate::csrf::OwnOrigin::RequestHost)
/// the own origin is the `Host` header (or the URI authority); forwarded headers are never read.
/// Middleware on a `ServiceRequest` passes `req.request()`.
///
/// # Errors
///
/// Returns [`CsrfError`](crate::csrf::CsrfError) when the policy's origin or a source header is
/// malformed or untrusted.
pub fn ensure_request_source_allowed(
    req: &HttpRequest,
    policy: &RequestSourcePolicy,
) -> Result<()> {
    ensure_request_source(
        header_value(req, header::ORIGIN),
        header_value(req, header::REFERER),
        header_value(req, header::HeaderName::from_static("sec-fetch-site")),
        policy,
        crate::csrf::arrival_host(
            req.headers()
                .get(header::HOST)
                .map(header::HeaderValue::as_bytes),
            req.uri()
                .authority()
                .map(actix_web::http::uri::Authority::as_str),
        ),
    )
}

fn header_value(req: &HttpRequest, name: header::HeaderName) -> Option<&str> {
    req.headers()
        .get(name)
        .map(|value| value.to_str().unwrap_or("\u{fffd}"))
}

#[cfg(test)]
mod tests;
