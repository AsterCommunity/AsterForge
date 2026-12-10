//! Axum CSRF adapter with explicit product route, source and error boundaries.
use crate::csrf::{CsrfError, CsrfTokenNames, RequestSourcePolicy};
use axum::{
    extract::{Request, State},
    middleware::Next,
    response::Response,
};
use http::{HeaderMap, header};
use std::sync::Arc;

/// Checks that the request's CSRF cookie and header under `names` match
/// ([`CsrfTokenNames::default`] for the default names), with the shared constant-time
/// comparison: the Axum twin of `csrf::actix::ensure_double_submit_token`.
///
/// # Errors
/// Returns a classified error for missing, empty or mismatched tokens.
pub fn ensure_double_submit_token(
    headers: &HeaderMap,
    names: &CsrfTokenNames,
) -> crate::csrf::Result<()> {
    let cookie = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|value| cookie::Cookie::parse_encoded(value.trim()).ok())
        .find(|cookie| cookie.name() == names.cookie_name());
    crate::csrf::ensure_token_values(
        cookie.as_ref().map(cookie::Cookie::value),
        headers
            .get(names.header_name())
            .and_then(|value| value.to_str().ok()),
    )
}

/// Checks the source headers of a request against `policy` ([`RequestSourcePolicy`]), like the
/// Actix adapter. Under [`OwnOrigin::RequestHost`](crate::csrf::OwnOrigin::RequestHost) the own
/// origin is the `Host` header (or the URI authority); forwarded headers are never read. Opaque
/// non-UTF-8 headers are invalid, including in optional mode.
///
/// # Errors
/// Returns a classified error for malformed, missing or untrusted source values.
pub fn ensure_request_source_allowed<B>(
    request: &http::Request<B>,
    policy: &RequestSourcePolicy,
) -> crate::csrf::Result<()> {
    let headers = request.headers();
    let value = |name| {
        headers
            .get(name)
            .map(|value| value.to_str().unwrap_or("\u{fffd}"))
    };
    crate::csrf::ensure_request_source(
        value("origin"),
        value("referer"),
        value("sec-fetch-site"),
        policy,
        crate::csrf::arrival_host(
            headers
                .get(http::header::HOST)
                .map(http::HeaderValue::as_bytes),
            request.uri().authority().map(http::uri::Authority::as_str),
        ),
    )
}

type Predicate = dyn Fn(&Request) -> bool + Send + Sync;
type SourceResolver = dyn Fn(&Request) -> Result<RequestSourcePolicy, Response> + Send + Sync;
type ErrorMapper = dyn Fn(CsrfError) -> Response + Send + Sync;

/// State for `from_fn_with_state(config, csrf)`. Product predicates decide cookie authentication.
#[derive(Clone)]
pub struct CsrfConfig {
    names: CsrfTokenNames,
    protect: Arc<Predicate>,
    source: Arc<SourceResolver>,
    map_error: Arc<ErrorMapper>,
}

impl CsrfConfig {
    /// Builds middleware with explicit product callbacks; safe methods always bypass protection.
    pub fn new<P, S, M>(names: CsrfTokenNames, protect: P, source: S, map_error: M) -> Self
    where
        P: Fn(&Request) -> bool + Send + Sync + 'static,
        S: Fn(&Request) -> Result<RequestSourcePolicy, Response> + Send + Sync + 'static,
        M: Fn(CsrfError) -> Response + Send + Sync + 'static,
    {
        Self {
            names,
            protect: Arc::new(protect),
            source: Arc::new(source),
            map_error: Arc::new(map_error),
        }
    }
}

/// Enforces source and double-submit checks on product-selected unsafe requests.
pub async fn csrf(State(config): State<CsrfConfig>, request: Request, next: Next) -> Response {
    if crate::csrf::is_unsafe_method(request.method()) && (config.protect)(&request) {
        let policy = match (config.source)(&request) {
            Ok(policy) => policy,
            Err(response) => return response,
        };
        let result = ensure_request_source_allowed(&request, &policy)
            .and_then(|()| ensure_double_submit_token(request.headers(), &config.names));
        if let Err(error) = result {
            return (config.map_error)(error);
        }
    }
    next.run(request).await
}

#[cfg(test)]
mod tests;
