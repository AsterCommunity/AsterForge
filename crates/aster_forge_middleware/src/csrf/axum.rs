//! Axum CSRF adapter with explicit product route, source and error boundaries.
use crate::csrf::{CsrfError, CsrfTokenNames, RequestSourceMode};
use axum::{
    extract::{Request, State},
    middleware::Next,
    response::Response,
};
use http::{HeaderMap, header};
use std::sync::Arc;

/// Runtime source policy supplied by product configuration.
#[derive(Clone)]
pub struct RequestSourcePolicy {
    /// Trusted canonical request scheme (e.g. configured HTTPS), not raw forwarded headers.
    pub scheme: String,
    /// Trusted canonical host/authority; product validates proxy provenance before using it.
    pub host: String,
    /// Already-normalized public site origins.
    pub public_site_origins: Vec<String>,
    /// Whether a trusted Origin/Referer is mandatory.
    pub mode: RequestSourceMode,
}

/// Checks decoded cookies and headers using the shared constant-time comparison.
///
/// # Errors
/// Returns a classified error for missing, empty or mismatched tokens.
pub fn ensure_double_submit_token_with_names(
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

/// Checks tokens using the default names.
///
/// # Errors
/// Returns a classified error for missing, empty or mismatched tokens.
pub fn ensure_double_submit_token(headers: &HeaderMap) -> crate::csrf::Result<()> {
    ensure_double_submit_token_with_names(headers, crate::csrf::default_csrf_token_names())
}

/// Checks request source headers against explicit trusted scheme/host and public origins.
/// Opaque non-UTF8 headers are invalid, including in optional mode.
///
/// # Errors
/// Returns a classified error for malformed, missing or untrusted source values.
pub fn ensure_request_source_allowed(
    headers: &HeaderMap,
    policy: &RequestSourcePolicy,
) -> crate::csrf::Result<()> {
    let origin = crate::csrf::request_origin(&policy.scheme, &policy.host)?;
    let value = |name| {
        headers
            .get(name)
            .map(|value| value.to_str().unwrap_or("\u{fffd}"))
    };
    crate::csrf::ensure_headers_allowed(
        value("origin"),
        value("referer"),
        value("sec-fetch-site"),
        &origin,
        &policy.public_site_origins,
        policy.mode,
    )
}

type Predicate = dyn Fn(&Request) -> bool + Send + Sync;
type SourceResolver = dyn Fn(&Request) -> Result<RequestSourcePolicy, Box<Response>> + Send + Sync;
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
        S: Fn(&Request) -> Result<RequestSourcePolicy, Box<Response>> + Send + Sync + 'static,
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
            Err(response) => return *response,
        };
        let result = ensure_request_source_allowed(request.headers(), &policy)
            .and_then(|()| ensure_double_submit_token_with_names(request.headers(), &config.names));
        if let Err(error) = result {
            return (config.map_error)(error);
        }
    }
    next.run(request).await
}

#[cfg(test)]
mod tests;
