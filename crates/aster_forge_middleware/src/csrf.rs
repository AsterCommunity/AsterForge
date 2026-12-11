//! Framework-neutral CSRF token and request-source validation.
//!
//! The checks themselves are crate-private: products reach each operation through one adapter
//! entry point (`csrf::actix` or `csrf::axum`, #615).
// Without an adapter the crate-private checks have no caller.
#![cfg_attr(
    all(not(test), not(any(feature = "actix", feature = "axum"))),
    expect(dead_code, reason = "only the Actix and Axum adapters call the checks")
)]
use http::header::{HeaderName, InvalidHeaderName};
use rand::RngExt;

#[cfg(feature = "actix")]
pub mod actix;
#[cfg(feature = "axum")]
pub mod axum;

/// The cookie name of [`CsrfTokenNames::default`].
///
/// A product that can share a browser origin with another Aster service configures its own
/// [`CsrfTokenNames`].
pub const CSRF_COOKIE: &str = "aster_csrf";
/// The header name of [`CsrfTokenNames::default`].
///
/// A product that can share a browser origin with another Aster service configures its own
/// [`CsrfTokenNames`].
pub const CSRF_HEADER: &str = "X-CSRF-Token";
const DEFAULT_CSRF_HEADER_LOWER: &str = "x-csrf-token";

const MAX_REQUEST_SCHEME_LEN: usize = 16;
const MAX_REQUEST_HOST_LEN: usize = 512;
const MAX_REFERER_AUTHORITY_LEN: usize = MAX_REQUEST_HOST_LEN + 16;
const MAX_SOURCE_HEADER_LEN: usize = 2048;
const MAX_SEC_FETCH_SITE_LEN: usize = 64;

/// Whether source headers are required or only validated when present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestSourceMode {
    /// Accept requests without source headers, but validate them when present.
    OptionalWhenPresent,
    /// Require a trusted `Origin` or `Referer` header for unsafe cookie-authenticated actions.
    Required,
}

/// Product-neutral CSRF failure category.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CsrfErrorKind {
    /// A configured CSRF cookie or header name was invalid.
    ///
    /// This can only be returned while constructing [`CsrfTokenNames`], not while validating a
    /// normal request.
    TokenNameInvalid,
    /// The CSRF cookie was missing.
    CookieMissing,
    /// The CSRF header was missing.
    HeaderMissing,
    /// The CSRF cookie and header did not match.
    TokenInvalid,
    /// `Sec-Fetch-Site` reported an untrusted source.
    RequestSourceUntrusted,
    /// `Origin` was present but not trusted.
    RequestOriginUntrusted,
    /// `Referer` was present but not trusted.
    RequestRefererUntrusted,
    /// Required source headers were missing.
    RequestSourceMissing,
    /// Request scheme was malformed or too long.
    RequestSchemeInvalid,
    /// Request host was malformed or too long.
    RequestHostInvalid,
    /// Origin header was malformed or too long.
    RequestOriginInvalid,
    /// Referer header was malformed or too long.
    RequestRefererInvalid,
    /// Generic source header validation failure.
    RequestHeaderValueInvalid,
}

impl CsrfErrorKind {
    /// A stable `snake_case` name for logs and metrics labels.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TokenNameInvalid => "token_name_invalid",
            Self::CookieMissing => "cookie_missing",
            Self::HeaderMissing => "header_missing",
            Self::TokenInvalid => "token_invalid",
            Self::RequestSourceUntrusted => "request_source_untrusted",
            Self::RequestOriginUntrusted => "request_origin_untrusted",
            Self::RequestRefererUntrusted => "request_referer_untrusted",
            Self::RequestSourceMissing => "request_source_missing",
            Self::RequestSchemeInvalid => "request_scheme_invalid",
            Self::RequestHostInvalid => "request_host_invalid",
            Self::RequestOriginInvalid => "request_origin_invalid",
            Self::RequestRefererInvalid => "request_referer_invalid",
            Self::RequestHeaderValueInvalid => "request_header_value_invalid",
        }
    }
}

/// Error returned by CSRF helper functions.
///
/// `Display` is the fixed [`Self::message`] and, for an oversized value, its byte limit: never a
/// header value, a token or a configured name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{message}{}", LimitSuffix(*max_bytes))]
pub struct CsrfError {
    kind: CsrfErrorKind,
    message: &'static str,
    max_bytes: Option<usize>,
}

impl CsrfError {
    pub(crate) const fn new(kind: CsrfErrorKind, message: &'static str) -> Self {
        Self {
            kind,
            message,
            max_bytes: None,
        }
    }

    /// A value longer than `max_bytes`.
    const fn too_long(kind: CsrfErrorKind, message: &'static str, max_bytes: usize) -> Self {
        Self {
            kind,
            message,
            max_bytes: Some(max_bytes),
        }
    }

    /// Returns the product-neutral failure category.
    #[must_use]
    pub fn kind(&self) -> CsrfErrorKind {
        self.kind
    }

    /// Returns the fixed diagnostic message (without the byte limit).
    #[must_use]
    pub const fn message(&self) -> &'static str {
        self.message
    }

    /// The byte limit an oversized value exceeded, when that is the failure.
    #[must_use]
    pub const fn max_bytes(&self) -> Option<usize> {
        self.max_bytes
    }
}

/// Renders an optional byte limit after a [`CsrfError`] message.
struct LimitSuffix(Option<usize>);

impl std::fmt::Display for LimitSuffix {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(max_bytes) => write!(formatter, " (more than {max_bytes} bytes)"),
            None => Ok(()),
        }
    }
}

/// Result type returned by CSRF helper functions.
pub type Result<T> = std::result::Result<T, CsrfError>;

/// Cookie and header names used by the double-submit token check.
///
/// Services that share a browser origin should configure service-specific names during startup to
/// avoid cookie/header collisions. Store this value in the product's startup state, app data, or a
/// process-wide `OnceLock`; do not switch names while a process is serving traffic because active
/// browser sessions would still hold the previous cookie name and frontend code may still send the
/// previous header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsrfTokenNames {
    cookie_name: String,
    header_name: HeaderName,
}

impl CsrfTokenNames {
    /// Builds CSRF token names after validating the cookie and header names.
    ///
    /// Cookie names are validated against the conservative RFC 6265 token character set. Header
    /// names are parsed through the framework-neutral HTTP header type and stored in lower-case
    /// form, which makes comparisons and CORS allow-list generation stable.
    ///
    /// # Errors
    ///
    /// Returns [`CsrfError`] when either token name is empty or contains invalid characters.
    pub fn new(cookie_name: impl Into<String>, header_name: impl AsRef<str>) -> Result<Self> {
        let cookie_name = cookie_name.into();
        validate_cookie_name(&cookie_name)?;
        let header_name = parse_header_name(header_name.as_ref())?;
        Ok(Self {
            cookie_name,
            header_name,
        })
    }

    /// Returns the configured CSRF cookie name.
    pub fn cookie_name(&self) -> &str {
        &self.cookie_name
    }

    /// Returns the configured CSRF request header name.
    pub fn header_name(&self) -> &HeaderName {
        &self.header_name
    }

    /// Returns the configured CSRF request header name as a lower-case string.
    ///
    /// This is useful when building `Access-Control-Allow-Headers` values for browser preflight
    /// responses.
    pub fn header_name_str(&self) -> &str {
        self.header_name.as_str()
    }
}

impl Default for CsrfTokenNames {
    fn default() -> Self {
        Self {
            cookie_name: CSRF_COOKIE.to_string(),
            header_name: HeaderName::from_static(DEFAULT_CSRF_HEADER_LOWER),
        }
    }
}

/// Returns whether `method` can mutate state and should be protected by CSRF checks: anything
/// but the safe methods of RFC 9110 §9.2.1 (`GET`, `HEAD`, `OPTIONS`, `TRACE`). It takes any
/// method type, so Axum's (`http` 1) and Actix's (`http` 0.2) both pass as they are.
#[must_use]
pub fn is_unsafe_method(method: &impl AsRef<str>) -> bool {
    !matches!(method.as_ref(), "GET" | "HEAD" | "OPTIONS" | "TRACE")
}

/// Builds a URL-safe random CSRF token.
#[must_use]
pub fn build_csrf_token() -> String {
    use base64::Engine;

    let mut bytes = [0_u8; 32];
    rand::rng().fill(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Validates raw source header values against the request and public-site origins.
///
/// A refusal is logged at DEBUG with its [`CsrfErrorKind::as_str`] reason only, never a header
/// value.
///
/// # Errors
///
/// Returns [`CsrfError`] when a header is too long, malformed, missing when required, or untrusted.
pub(crate) fn ensure_headers_allowed(
    origin: Option<&str>,
    referer: Option<&str>,
    sec_fetch_site: Option<&str>,
    request_origin: &str,
    public_site_origins: &[String],
    mode: RequestSourceMode,
) -> Result<()> {
    logged_refusal(check_headers(
        origin,
        referer,
        sec_fetch_site,
        request_origin,
        public_site_origins,
        mode,
    ))
}

/// Where a request may come from: the service's own origin and further trusted origins. Both
/// adapters take it the same way (#615 follow-up).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestSourcePolicy {
    /// The service's own origin.
    pub own_origin: OwnOrigin,
    /// Further trusted origins, already normalized (the public site, a separate frontend).
    pub public_site_origins: Vec<String>,
    /// Whether a trusted `Origin` or `Referer` is required.
    pub mode: RequestSourceMode,
}

/// The service's own origin, which a request's `Origin` or `Referer` may name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnOrigin {
    /// The product's configured public origin: the scheme and host browsers use (`https` behind
    /// a TLS-terminating proxy). Use it once the product has one; then the request's `Host` is
    /// not trusted.
    Configured {
        /// The scheme browsers use to reach the service.
        scheme: String,
        /// The host and port browsers use to reach the service.
        host: String,
    },
    /// The host the request arrived with: its `Host` header (the URI authority over HTTP/2),
    /// never `Forwarded` or `X-Forwarded-*`. For a product without a configured public origin
    /// yet (a fresh install, before the admin sets the public URL): an `Origin` or `Referer`
    /// whose host and port equal it, over `http` or `https`, is the service's own.
    ///
    /// This is sound against CSRF: a cross-site page cannot set `Host`, and the forwarded headers
    /// it could name are never read. Behind a proxy that rewrites `Host`, it refuses (configure
    /// the public origin); it never lets a foreign origin through. Trust in `Host` is unsafe for
    /// building URLs, not for this comparison.
    RequestHost,
}

/// Checks a request's `Origin`, `Referer` and `Sec-Fetch-Site` values (`None` when absent; an
/// opaque non-UTF-8 value is passed as `"\u{fffd}"`, which never validates) against `policy`;
/// `request_host` is the host the request arrived with (its `Host` header, or the URI authority),
/// read by the adapter. The one source check both adapters translate their requests into.
///
/// # Errors
///
/// Returns [`CsrfError`] when the own origin is malformed, or a header is too long, malformed,
/// missing when required, or untrusted.
pub(crate) fn ensure_request_source(
    origin: Option<&str>,
    referer: Option<&str>,
    sec_fetch_site: Option<&str>,
    policy: &RequestSourcePolicy,
    request_host: Option<&str>,
) -> Result<()> {
    let trusted = match &policy.own_origin {
        OwnOrigin::Configured { scheme, host } => Some((request_origin(scheme, host)?, None)),
        OwnOrigin::RequestHost => match request_host {
            Some(host) => Some((
                request_origin("https", host)?,
                Some(request_origin("http", host)?),
            )),
            // No host to compare: only the public origins are trusted.
            None => None,
        },
    };
    let (own, other_scheme) = trusted.unwrap_or_default();
    let mut public_site_origins = std::borrow::Cow::Borrowed(policy.public_site_origins.as_slice());
    if let Some(other) = other_scheme {
        public_site_origins.to_mut().push(other);
    }
    ensure_headers_allowed(
        origin,
        referer,
        sec_fetch_site,
        &own,
        &public_site_origins,
        policy.mode,
    )
}

/// The host a request arrived with: its `Host` header, else the URI authority (HTTP/2's
/// `:authority`). Never a forwarded header.
pub(crate) fn arrival_host<'a>(
    host_header: Option<&'a [u8]>,
    uri_authority: Option<&'a str>,
) -> Option<&'a str> {
    host_header
        .map(|value| std::str::from_utf8(value).unwrap_or("\u{fffd}"))
        .or(uri_authority)
}

/// Logs a CSRF refusal at DEBUG: its reason, never the token or a header value.
fn logged_refusal(result: Result<()>) -> Result<()> {
    if let Err(error) = &result {
        aster_forge_logging::debug!(reason = error.kind().as_str(), "CSRF refused the request");
    }
    result
}

fn check_headers(
    origin: Option<&str>,
    referer: Option<&str>,
    sec_fetch_site: Option<&str>,
    request_origin: &str,
    public_site_origins: &[String],
    mode: RequestSourceMode,
) -> Result<()> {
    let fetch_site = source_header_value(
        sec_fetch_site,
        MAX_SEC_FETCH_SITE_LEN,
        "Sec-Fetch-Site header is too long",
        CsrfErrorKind::RequestHeaderValueInvalid,
    )?
    .map(str::to_ascii_lowercase);

    if fetch_site.as_ref().is_some_and(|value| !value.is_ascii()) {
        return Err(CsrfError::new(
            CsrfErrorKind::RequestHeaderValueInvalid,
            "invalid Sec-Fetch-Site header",
        ));
    }

    if let Some("cross-site" | "none") = fetch_site.as_deref() {
        return Err(CsrfError::new(
            CsrfErrorKind::RequestSourceUntrusted,
            "untrusted request source for cookie-authenticated action",
        ));
    }
    let same_site_fetch = fetch_site.as_deref() == Some("same-site");

    if let Some(origin) = source_header_value(
        origin,
        MAX_SOURCE_HEADER_LEN,
        "Origin header is too long",
        CsrfErrorKind::RequestOriginInvalid,
    )?
    .map(|value| normalize_origin(value, CsrfErrorKind::RequestOriginInvalid))
    .transpose()?
    {
        if origin_is_trusted(&origin, request_origin, public_site_origins) {
            return Ok(());
        }
        return Err(CsrfError::new(
            CsrfErrorKind::RequestOriginUntrusted,
            "untrusted request origin for cookie-authenticated action",
        ));
    }

    if let Some(referer) = trimmed_header_value(referer) {
        let referer_origin = origin_from_url(referer)?;
        if origin_is_trusted(&referer_origin, request_origin, public_site_origins) {
            return Ok(());
        }
        return Err(CsrfError::new(
            CsrfErrorKind::RequestRefererUntrusted,
            "untrusted request referer for cookie-authenticated action",
        ));
    }

    if same_site_fetch {
        return Err(CsrfError::new(
            CsrfErrorKind::RequestSourceUntrusted,
            "missing trusted request source for same-site cookie-authenticated action",
        ));
    }

    match mode {
        RequestSourceMode::OptionalWhenPresent => Ok(()),
        RequestSourceMode::Required => Err(CsrfError::new(
            CsrfErrorKind::RequestSourceMissing,
            "missing request source for cookie-authenticated action",
        )),
    }
}

fn validate_cookie_name(cookie_name: &str) -> Result<()> {
    if cookie_name.is_empty() {
        return Err(CsrfError::new(
            CsrfErrorKind::TokenNameInvalid,
            "CSRF cookie name cannot be empty",
        ));
    }
    if cookie_name
        .bytes()
        .any(|byte| byte <= 0x20 || byte >= 0x7f || b"()<>@,;:\\\"/[]?={}".contains(&byte))
    {
        return Err(CsrfError::new(
            CsrfErrorKind::TokenNameInvalid,
            "CSRF cookie name contains invalid characters",
        ));
    }
    Ok(())
}

fn parse_header_name(header_name: &str) -> Result<HeaderName> {
    HeaderName::from_bytes(header_name.as_bytes()).map_err(|error| header_name_error(&error))
}

fn header_name_error(_: &InvalidHeaderName) -> CsrfError {
    CsrfError::new(CsrfErrorKind::TokenNameInvalid, "invalid CSRF header name")
}

/// Builds a bounded, normalized origin from product-trusted scheme and host values.
///
/// # Errors
/// Returns a classified error for malformed or oversized input.
pub(crate) fn request_origin(scheme: &str, host: &str) -> Result<String> {
    ensure_value_len(
        scheme,
        MAX_REQUEST_SCHEME_LEN,
        "request scheme is too long",
        CsrfErrorKind::RequestSchemeInvalid,
    )?;
    ensure_value_len(
        host,
        MAX_REQUEST_HOST_LEN,
        "request host is too long",
        CsrfErrorKind::RequestHostInvalid,
    )?;
    #[expect(
        clippy::map_err_ignore,
        reason = "`CsrfError` is a kind and fixed text by design; the origin parser's error adds \
                  nothing a caller branches on, and the request's value never reaches the error \
                  (R1)"
    )]
    let origin = normalize_origin(
        &format!("{scheme}://{host}"),
        CsrfErrorKind::RequestHostInvalid,
    )
    .map_err(|_| CsrfError::new(CsrfErrorKind::RequestHostInvalid, "invalid request host"))?;
    Ok(origin)
}

fn normalize_origin(origin: &str, kind: CsrfErrorKind) -> Result<String> {
    #[expect(
        clippy::map_err_ignore,
        reason = "`CsrfError` is a kind and fixed text by design; the origin parser's error adds \
                  nothing a caller branches on, and the request's value never reaches the error \
                  (R1)"
    )]
    let origin = aster_forge_utils::url::normalize_origin(
        origin,
        aster_forge_utils::url::OriginWildcard::Refused,
    )
    .map_err(|_| CsrfError::new(kind, "invalid origin"))?;
    Ok(origin)
}

fn origin_is_trusted(origin: &str, request_origin: &str, public_site_origins: &[String]) -> bool {
    origin == request_origin || public_site_origins.iter().any(|allowed| allowed == origin)
}

fn source_header_value<'a>(
    value: Option<&'a str>,
    max_len: usize,
    message: &'static str,
    kind: CsrfErrorKind,
) -> Result<Option<&'a str>> {
    let Some(value) = trimmed_header_value(value) else {
        return Ok(None);
    };
    ensure_value_len(value, max_len, message, kind)?;
    Ok(Some(value))
}

fn trimmed_header_value(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn ensure_value_len(
    value: &str,
    max_len: usize,
    message: &'static str,
    kind: CsrfErrorKind,
) -> Result<()> {
    if value.len() > max_len {
        return Err(CsrfError::too_long(kind, message, max_len));
    }
    Ok(())
}

fn origin_from_url(url: &str) -> Result<String> {
    let (scheme, rest) = url.split_once("://").ok_or_else(|| {
        CsrfError::new(
            CsrfErrorKind::RequestSchemeInvalid,
            "invalid Referer header",
        )
    })?;
    ensure_value_len(
        scheme,
        MAX_REQUEST_SCHEME_LEN,
        "Referer scheme is too long",
        CsrfErrorKind::RequestSchemeInvalid,
    )?;

    let authority = rest
        .split_once(['/', '?', '#'])
        .map_or(rest, |(authority, _)| authority);
    ensure_value_len(
        authority,
        MAX_REFERER_AUTHORITY_LEN,
        "Referer authority is too long",
        CsrfErrorKind::RequestRefererInvalid,
    )?;

    #[expect(
        clippy::map_err_ignore,
        reason = "`CsrfError` is a kind and fixed text by design; the origin parser's error adds \
                  nothing a caller branches on, and the request's value never reaches the error \
                  (R1)"
    )]
    let origin = normalize_origin(
        &format!("{}://{}", scheme.to_ascii_lowercase(), authority),
        CsrfErrorKind::RequestRefererInvalid,
    )
    .map_err(|_| {
        CsrfError::new(
            CsrfErrorKind::RequestRefererInvalid,
            "invalid Referer header",
        )
    })?;
    Ok(origin)
}

/// Compares decoded double-submit values in constant time for equal-length tokens.
///
/// A refusal is logged at DEBUG with its [`CsrfErrorKind::as_str`] reason only, never a token.
///
/// # Errors
/// Returns a classified error for missing, empty, or mismatched values.
pub(crate) fn ensure_token_values(cookie: Option<&str>, header: Option<&str>) -> Result<()> {
    logged_refusal(check_token_values(cookie, header))
}

fn check_token_values(cookie: Option<&str>, header: Option<&str>) -> Result<()> {
    let cookie = cookie
        .ok_or_else(|| CsrfError::new(CsrfErrorKind::CookieMissing, "missing CSRF cookie"))?;
    let header = header
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| CsrfError::new(CsrfErrorKind::HeaderMissing, "missing CSRF header"))?;
    // Issued token lengths are public. Compare the secret bytes in constant time.
    if !aster_forge_crypto::constant_time_eq(header.as_bytes(), cookie.as_bytes()) {
        return Err(CsrfError::new(
            CsrfErrorKind::TokenInvalid,
            "invalid CSRF token",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
