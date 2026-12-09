//! Actix request/cookie adapter for the shared CSRF core.
use crate::csrf::request_origin;
use crate::csrf::{CsrfError, CsrfErrorKind, RequestSourceMode, Result, ensure_headers_allowed};
use actix_web::{HttpRequest, dev::ServiceRequest, http::header};
use std::sync::OnceLock;

/// CSRF names adapted to Actix's HTTP 0.2 header type. Validation remains in the shared core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsrfTokenNames {
    shared: crate::csrf::CsrfTokenNames,
    header_name: header::HeaderName,
}

impl CsrfTokenNames {
    /// Validates product names and adapts the validated header to Actix.
    ///
    /// # Errors
    /// Returns a classified error for invalid cookie/header names.
    pub fn new(cookie_name: impl Into<String>, header_name: impl AsRef<str>) -> Result<Self> {
        let shared = crate::csrf::CsrfTokenNames::new(cookie_name, header_name)?;
        let header_name = header::HeaderName::from_bytes(shared.header_name_str().as_bytes())
            .map_err(|_| {
                CsrfError::new(CsrfErrorKind::TokenNameInvalid, "invalid CSRF header name")
            })?;
        Ok(Self {
            shared,
            header_name,
        })
    }
    /// Configured cookie name.
    #[must_use]
    pub fn cookie_name(&self) -> &str {
        self.shared.cookie_name()
    }
    /// Actix header name, preserving the existing transport API.
    #[must_use]
    pub fn header_name(&self) -> &header::HeaderName {
        &self.header_name
    }
    /// Canonical lowercase name for CORS and string-based header APIs.
    #[must_use]
    pub fn header_name_str(&self) -> &str {
        self.shared.header_name_str()
    }
}

impl Default for CsrfTokenNames {
    fn default() -> Self {
        Self {
            shared: crate::csrf::CsrfTokenNames::default(),
            header_name: header::HeaderName::from_static("x-csrf-token"),
        }
    }
}

/// Immutable default names adapted to Actix's header type.
#[must_use]
pub fn default_csrf_token_names() -> &'static CsrfTokenNames {
    static NAMES: OnceLock<CsrfTokenNames> = OnceLock::new();
    NAMES.get_or_init(CsrfTokenNames::default)
}
/// Ensures an Actix request contains matching CSRF cookie and header values.
///
/// This uses [`default_csrf_token_names`]. Prefer [`ensure_double_submit_token_with_names`] in
/// products that can run beside another Aster service on the same browser origin.
///
/// # Errors
///
/// Returns [`CsrfError`] when the cookie or header is missing, empty, or does not match.
pub fn ensure_double_submit_token(req: &HttpRequest) -> Result<()> {
    ensure_double_submit_token_with_names(req, default_csrf_token_names())
}

/// Ensures an Actix request contains matching CSRF cookie and header values using custom names.
///
/// The helper only performs the double-submit comparison. Product middleware should decide when to
/// call it, usually for unsafe methods authenticated by cookies. Pair it with request-source
/// validation to reject cross-site writes before checking the token value.
///
/// # Errors
///
/// Returns [`CsrfError`] when the configured cookie or header is missing, empty, or does not match.
pub fn ensure_double_submit_token_with_names(
    req: &HttpRequest,
    names: &CsrfTokenNames,
) -> Result<()> {
    let cookie = req.cookie_0_18(names.cookie_name());
    crate::csrf::ensure_token_values(
        cookie.as_ref().map(actix_web::cookie_0_18::Cookie::value),
        req.headers()
            .get(names.header_name_str())
            .and_then(|value| value.to_str().ok()),
    )
}

/// Ensures an Actix service request contains matching CSRF cookie and header values.
///
/// This uses [`default_csrf_token_names`]. Prefer [`ensure_service_double_submit_token_with_names`]
/// in products that configure service-specific token names.
///
/// # Errors
///
/// Returns [`CsrfError`] when the cookie or header is missing, empty, or does not match.
pub fn ensure_service_double_submit_token(req: &ServiceRequest) -> Result<()> {
    ensure_double_submit_token(req.request())
}

/// Ensures an Actix service request contains matching CSRF cookie and header values using custom
/// names.
///
/// # Errors
///
/// Returns [`CsrfError`] when the configured cookie or header is missing, empty, or does not match.
pub fn ensure_service_double_submit_token_with_names(
    req: &ServiceRequest,
    names: &CsrfTokenNames,
) -> Result<()> {
    ensure_double_submit_token_with_names(req.request(), names)
}

/// Validates source headers for an Actix request.
///
/// # Errors
///
/// Returns [`CsrfError`] when the request origin or source headers are malformed or untrusted.
pub fn ensure_request_source_allowed(
    req: &HttpRequest,
    public_site_origins: &[String],
    mode: RequestSourceMode,
) -> Result<()> {
    let conn = req.connection_info();
    let request_origin = request_origin(conn.scheme(), conn.host())?;
    ensure_headers_allowed(
        header_value(req, header::ORIGIN),
        header_value(req, header::REFERER),
        header_value(req, header::HeaderName::from_static("sec-fetch-site")),
        &request_origin,
        public_site_origins,
        mode,
    )
}

/// Validates source headers for an Actix service request.
///
/// # Errors
///
/// Returns [`CsrfError`] when the request origin or source headers are malformed or untrusted.
pub fn ensure_service_request_source_allowed(
    req: &ServiceRequest,
    public_site_origins: &[String],
    mode: RequestSourceMode,
) -> Result<()> {
    let conn = req.connection_info();
    let request_origin = request_origin(conn.scheme(), conn.host())?;
    ensure_headers_allowed(
        header_value(req.request(), header::ORIGIN),
        header_value(req.request(), header::REFERER),
        header_value(
            req.request(),
            header::HeaderName::from_static("sec-fetch-site"),
        ),
        &request_origin,
        public_site_origins,
        mode,
    )
}

/// Whether an Actix method needs CSRF protection.
#[must_use]
pub fn is_unsafe_method(method: &actix_web::http::Method) -> bool {
    !matches!(method.as_str(), "GET" | "HEAD" | "OPTIONS" | "TRACE")
}
fn header_value(req: &HttpRequest, name: header::HeaderName) -> Option<&str> {
    req.headers()
        .get(name)
        .map(|value| value.to_str().unwrap_or("\u{fffd}"))
}

#[cfg(test)]
mod tests;
