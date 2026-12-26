//! URL and origin normalization helpers.
//!
//! This module contains product-neutral URL rules shared by Aster services. It normalizes HTTP
//! origins for CORS and public-site matching, validates HTTP base URLs used by integrations, and
//! exposes small predicates for OAuth-style redirect and endpoint checks. Callers still decide
//! whether failures are configuration errors, validation errors, or domain-specific errors.

use std::cell::Cell;

use http::Uri;
use url::{SyntaxViolation, Url};

use crate::{Result, UtilsError};

mod credentialed;

pub use credentialed::CredentialedUrl;

/// Options for [`normalize_http_base_url`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpBaseUrlOptions {
    /// Whether empty input should return `None`.
    pub allow_empty: bool,
    /// Whether query strings and fragments should be rejected.
    pub forbid_query_fragment: bool,
}

impl HttpBaseUrlOptions {
    /// Creates options for a required base URL without query or fragment components.
    #[must_use]
    pub const fn required_without_query_fragment() -> Self {
        Self {
            allow_empty: false,
            forbid_query_fragment: true,
        }
    }

    /// Creates options for an optional base URL without query or fragment components.
    #[must_use]
    pub const fn optional_without_query_fragment() -> Self {
        Self {
            allow_empty: true,
            forbid_query_fragment: true,
        }
    }
}

/// Why a URL or an origin was refused. The value itself is never included: URLs can carry
/// credentials.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum UrlProblem {
    /// The value is empty or only whitespace.
    #[error("must not be empty")]
    Empty,
    /// [`Url::parse`] refused the value; the problem names the syntax rule and holds no part of
    /// the value.
    #[error("must be an absolute URL ({0})")]
    NotAbsolute(UrlParseProblem),
    /// The URL does not use `http` or `https`, or has no host.
    #[error("must use http or https and include a host")]
    NotHttp,
    /// The URL has no authority host to attach credentials to, or cannot be a base.
    #[error("must include an authority host for credentials")]
    NoCredentialHost,
    /// The URL already carries userinfo.
    #[error("must not include userinfo")]
    HasUserinfo,
    /// The URL's scheme cannot carry a username.
    #[error("does not support a username")]
    UsernameUnsupported,
    /// The URL's scheme cannot carry a password.
    #[error("does not support a password")]
    PasswordUnsupported,
    /// The URL has a query or a fragment where neither is allowed.
    #[error("must not include a query or fragment")]
    HasQueryOrFragment,
    /// The origin is not a valid URI.
    #[error("is not a valid origin")]
    MalformedOrigin,
    /// The origin has no scheme.
    #[error("must include http:// or https://")]
    MissingScheme,
    /// The origin's scheme is neither HTTP(S) nor one the caller allowed.
    #[error("uses an unsupported scheme")]
    UnsupportedScheme,
    /// The origin has no host.
    #[error("must include a host")]
    MissingHost,
    /// The origin has a query.
    #[error("must not include query parameters")]
    HasQuery,
    /// The origin has a path other than `/`.
    #[error("must not include a path")]
    HasPath,
    /// The value is the wildcard `*` where only concrete origins are allowed.
    #[error("must not be a wildcard")]
    Wildcard,
    /// The value is not a JSON array of strings.
    #[error("must be a JSON array of origins")]
    NotOriginArray,
}

/// Why [`Url::parse`] refused a value: the syntax rule it broke, never the value. Forge's own
/// type over the `url` crate's `ParseError`, so a `url` upgrade is not a Forge breaking change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum UrlParseProblem {
    /// The value has no scheme, so it is relative, and there is no base to resolve it against.
    #[error("relative URL without a base")]
    RelativeWithoutBase,
    /// The host is empty.
    #[error("empty host")]
    EmptyHost,
    /// The host is not a valid domain name: a forbidden character, or an invalid international
    /// domain name.
    #[error("invalid domain")]
    InvalidDomain,
    /// The host is not a valid IPv4 or IPv6 address.
    #[error("invalid IP address")]
    InvalidIpAddress,
    /// The port is not a number from 0 to 65535.
    #[error("invalid port number")]
    InvalidPort,
    /// Any other rule of the URL standard.
    #[error("invalid URL syntax")]
    Other,
}

/// The rule `url`'s parser reports, without its text.
impl From<url::ParseError> for UrlParseProblem {
    #[expect(
        clippy::match_same_arms,
        reason = "the named variants are `Other` by choice; the wildcard arm is the one \
                  `ParseError`'s `#[non_exhaustive]` requires, for variants `url` adds later"
    )]
    fn from(error: url::ParseError) -> Self {
        match error {
            url::ParseError::RelativeUrlWithoutBase => Self::RelativeWithoutBase,
            url::ParseError::EmptyHost => Self::EmptyHost,
            url::ParseError::IdnaError | url::ParseError::InvalidDomainCharacter => {
                Self::InvalidDomain
            }
            url::ParseError::InvalidIpv4Address | url::ParseError::InvalidIpv6Address => {
                Self::InvalidIpAddress
            }
            url::ParseError::InvalidPort => Self::InvalidPort,
            url::ParseError::RelativeUrlWithCannotBeABaseBase
            | url::ParseError::SetHostOnCannotBeABaseUrl
            | url::ParseError::Overflow => Self::Other,
            // `ParseError` is non-exhaustive: rules it adds later are `Other` until named here.
            _ => Self::Other,
        }
    }
}

const fn invalid(field: &'static str, problem: UrlProblem) -> UtilsError {
    UtilsError::InvalidUrl { field, problem }
}

/// Returns whether `url` uses `http` or `https`.
#[must_use]
pub fn has_http_scheme(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

/// Parses a URL and maps parser failures into [`UtilsError`].
///
/// The parser requires an absolute URL. `field` labels the value in the error, so callers can
/// name the field or operation that supplied it, then map [`UtilsError`] into their own
/// validation or configuration error category at the application boundary.
///
/// # Errors
///
/// Returns [`UrlProblem::NotAbsolute`] when `value` is not an absolute URL accepted by
/// [`Url::parse`].
pub fn parse_url(value: &str, field: &'static str) -> Result<Url> {
    Url::parse(value).map_err(|error| invalid(field, UrlProblem::NotAbsolute(error.into())))
}

/// Parses an absolute base URL and injects raw credentials through [`Url`] setters.
///
/// `base_url` must include a host and must not already contain userinfo. The raw username and
/// password are never trimmed or interpolated into a string, so reserved characters are encoded
/// exactly once by the URL implementation. Passing `None` for the username with a password is the
/// password-only form used by Redis.
///
/// The returned URL contains credentials. Callers must keep it out of logs, debug output, health
/// details, and error context.
///
/// # Errors
///
/// Returns an error when `base_url` is invalid, has no authority host, cannot be a base URL,
/// already contains userinfo, or does not support the requested username or password components.
pub fn url_with_credentials(
    base_url: &str,
    username: Option<&str>,
    password: Option<&str>,
    field: &'static str,
) -> Result<Url> {
    let has_explicit_userinfo = Cell::new(false);
    let record_syntax_violation = |violation| {
        if violation == SyntaxViolation::EmbeddedCredentials {
            has_explicit_userinfo.set(true);
        }
    };
    let mut url = Url::options()
        .syntax_violation_callback(Some(&record_syntax_violation))
        .parse(base_url)
        .map_err(|error| invalid(field, UrlProblem::NotAbsolute(error.into())))?;
    if url.host_str().is_none_or(str::is_empty) || url.cannot_be_a_base() {
        return Err(invalid(field, UrlProblem::NoCredentialHost));
    }

    if has_explicit_userinfo.get() || !url.username().is_empty() || url.password().is_some() {
        return Err(invalid(field, UrlProblem::HasUserinfo));
    }

    if username.is_none() && password.is_none() {
        return Ok(url);
    }

    // `Url` percent-encodes userinfo but leaves `%` itself alone, so a raw `%2F` would decode to
    // `/`. Escaping `%` first makes every raw value round-trip exactly.
    let username = username.map(|value| value.replace('%', "%25"));
    let password = password.map(|value| value.replace('%', "%25"));
    url.set_username(username.as_deref().unwrap_or_default())
        .map_err(|()| invalid(field, UrlProblem::UsernameUnsupported))?;
    url.set_password(password.as_deref())
        .map_err(|()| invalid(field, UrlProblem::PasswordUnsupported))?;
    Ok(url)
}

/// Parses a required absolute HTTP or HTTPS URL with a host.
///
/// Paths, queries, and fragments are preserved. This is intended for ordinary
/// navigation or redirect targets rather than base URLs used for path joining.
///
/// # Errors
///
/// Returns an error when the value is empty, is not an absolute URL, does not use HTTP(S), or has
/// no host.
pub fn parse_http_url(value: &str, field: &'static str) -> Result<Url> {
    let normalized = value.trim();
    if normalized.is_empty() {
        return Err(invalid(field, UrlProblem::Empty));
    }

    let parsed = parse_url(normalized, field)?;
    if !has_http_scheme(&parsed) || parsed.host_str().is_none() {
        return Err(invalid(field, UrlProblem::NotHttp));
    }
    Ok(parsed)
}

/// Normalizes an HTTP base URL.
///
/// Surrounding whitespace and trailing slashes are removed before parsing. The URL must be absolute,
/// use `http` or `https`, and include a host. When `options.forbid_query_fragment` is set, query
/// strings and fragments are rejected so callers can safely append paths.
///
/// # Errors
///
/// Returns an error when a required value is empty, the URL is invalid or lacks an HTTP(S) host,
/// or query and fragment components are present while forbidden by `options`.
pub fn normalize_http_base_url(
    value: &str,
    field: &'static str,
    options: HttpBaseUrlOptions,
) -> Result<Option<String>> {
    let normalized = value.trim().trim_end_matches('/').to_string();
    if normalized.is_empty() {
        if options.allow_empty {
            return Ok(None);
        }
        return Err(invalid(field, UrlProblem::Empty));
    }

    let parsed = parse_url(&normalized, field)?;
    if !has_http_scheme(&parsed) || parsed.host_str().is_none() {
        return Err(invalid(field, UrlProblem::NotHttp));
    }
    if options.forbid_query_fragment && (parsed.query().is_some() || parsed.fragment().is_some()) {
        return Err(invalid(field, UrlProblem::HasQueryOrFragment));
    }

    Ok(Some(normalized))
}

/// Whether [`normalize_origin`] accepts the wildcard origin `*` (a CORS allowlist does; a single
/// request or site origin never does).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OriginWildcard {
    /// `*` is returned unchanged.
    Allowed,
    /// `*` is malformed, like any other value that is not an origin.
    Refused,
}

/// Normalizes an HTTP origin for CORS and public-site comparisons.
///
/// The returned value is lowercase `scheme://authority`. Paths other than `/`, query strings,
/// fragments, and userinfo are rejected. With [`OriginWildcard::Allowed`], `*` is returned
/// unchanged.
///
/// # Errors
///
/// Returns an error when the origin is empty, malformed, lacks an HTTP(S) scheme or authority, or
/// contains userinfo, a query, or a non-root path.
pub fn normalize_origin(origin: &str, wildcard: OriginWildcard) -> Result<String> {
    normalize_origin_with_additional_schemes(origin, wildcard, &[])
}

/// Normalizes an origin while accepting explicitly selected non-HTTP schemes.
///
/// Additional schemes only affect syntax validation. Callers must still apply their own exact
/// origin allowlist; accepting a scheme here does not authorize every origin using that scheme.
///
/// # Errors
///
/// Returns an error when the origin is empty or malformed, its scheme is not HTTP(S) or listed in
/// `additional_schemes`, it has no authority, or it contains userinfo, a query, or a non-root path.
pub fn normalize_origin_with_additional_schemes(
    origin: &str,
    wildcard: OriginWildcard,
    additional_schemes: &[&str],
) -> Result<String> {
    const FIELD: &str = "origin";
    let trimmed = origin.trim();
    if trimmed.is_empty() {
        return Err(invalid(FIELD, UrlProblem::Empty));
    }

    if wildcard == OriginWildcard::Allowed && trimmed == "*" {
        return Ok("*".to_string());
    }

    #[expect(
        clippy::map_err_ignore,
        reason = "`InvalidUri` only says the origin is malformed, which `MalformedOrigin` states, \
                  and `UtilsError` never carries the value"
    )]
    let uri: Uri = trimmed
        .parse()
        .map_err(|_| invalid(FIELD, UrlProblem::MalformedOrigin))?;

    let scheme = uri
        .scheme_str()
        .ok_or(invalid(FIELD, UrlProblem::MissingScheme))?;

    if scheme != "http" && scheme != "https" && !additional_schemes.contains(&scheme) {
        return Err(invalid(FIELD, UrlProblem::UnsupportedScheme));
    }

    let authority = uri
        .authority()
        .ok_or(invalid(FIELD, UrlProblem::MissingHost))?;

    if authority.as_str().contains('@') {
        return Err(invalid(FIELD, UrlProblem::HasUserinfo));
    }

    if uri.path_and_query().and_then(|pq| pq.query()).is_some() {
        return Err(invalid(FIELD, UrlProblem::HasQuery));
    }

    let path = uri.path();
    if !path.is_empty() && path != "/" {
        return Err(invalid(FIELD, UrlProblem::HasPath));
    }

    Ok(format!(
        "{}://{}",
        scheme.to_ascii_lowercase(),
        authority.as_str().to_ascii_lowercase()
    ))
}

/// The field label of public-site origin errors.
const PUBLIC_SITE_URL: &str = "public_site_url";

/// Parses a JSON array of public site origins.
///
/// Empty input is rejected because a public-site URL configuration value should either be absent
/// at the product layer or contain an explicit JSON array. Empty strings inside the array are
/// ignored so operators can clean up accidental blank entries without blocking the whole value.
///
/// # Errors
///
/// Returns an error when the input is empty or is not a JSON array of strings.
fn parse_public_site_origin_entries(value: &str) -> Result<Vec<String>> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(invalid(PUBLIC_SITE_URL, UrlProblem::NotOriginArray));
    }

    // serde_json's message quotes parts of the value, so only the rule is reported.
    #[expect(
        clippy::map_err_ignore,
        reason = "hiding is the point: serde_json's message quotes parts of the value"
    )]
    let entries = serde_json::from_str::<Vec<String>>(trimmed)
        .map_err(|_| invalid(PUBLIC_SITE_URL, UrlProblem::NotOriginArray))?;

    Ok(entries
        .into_iter()
        .map(|origin| origin.trim().to_string())
        .filter(|origin| !origin.is_empty())
        .collect())
}

/// Normalizes a public site origin.
///
/// Public-site origins intentionally reject wildcards because they are used for selecting concrete
/// callback, CSRF, and frontend URLs.
///
/// # Errors
///
/// Returns an error for wildcard input or any origin rejected by [`normalize_origin`].
pub fn normalize_public_site_origin(origin: &str) -> Result<String> {
    if origin.trim() == "*" {
        return Err(invalid(PUBLIC_SITE_URL, UrlProblem::Wildcard));
    }

    normalize_origin(origin, OriginWildcard::Refused).map_err(|error| match error {
        UtilsError::InvalidUrl { problem, .. } => invalid(PUBLIC_SITE_URL, problem),
        other @ (UtilsError::InvalidNumber { .. }
        | UtilsError::PathOutsideBaseDir
        | UtilsError::UniqueUuidExhausted { .. }
        | UtilsError::ReverseDns(_)) => other,
    })
}

/// One configured public origin, `scheme://authority` (normalized, no trailing slash), chosen
/// for a request by [`PublicSiteOrigins::for_request`], its only constructor: the origin a mailed
/// link points at (`aster_forge_auth`'s link mails build their URL on it).
///
/// A plain `http://` origin is accepted: it is the operator's deployment (a LAN install, say).
/// The link's landing page then submits the token over cleartext HTTP, a risk the deployment
/// owns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicOrigin(String);

impl PublicOrigin {
    /// The origin, `scheme://authority` without a trailing slash.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The origin a request came in on, resolved once per request by Forge's client-address
/// middleware with the trusted proxies ([`TrustedProxies::request_origin`](crate::net::TrustedProxies::request_origin),
/// its only constructor): the connection's scheme and `Host`, or a trusted proxy's
/// `X-Forwarded-Proto` / `X-Forwarded-Host`. Products read it from the request
/// (`aster_forge_middleware::client_ip`), never build it from headers.
///
/// The scheme is the connection's (or the trusted proxy's); the `Host` is still the client's
/// choice, which any page can make match its own `Origin` (DNS rebinding points an attacker's
/// name at the server). So it only picks among what the deployment configured or decides what
/// the response itself looks like, and is never an allow decision on its own:
/// [`PublicSiteOrigins::for_request`] picks the configured origin it names (a mailed link's
/// origin, never the `Host` itself), `aster_forge_auth`'s cookie transport takes the configured scheme of its host
/// ([`PublicSiteOrigins::scheme_for`]) or else its own scheme, and
/// `aster_forge_auth`'s source check compares an `Origin` with it only while no public origin is
/// configured (the browser sends that host's cookies only, so a match proves nothing about another
/// host's session). A cross-origin policy such as CORS must not read it: its same-origin pass is
/// [`PublicSiteOrigins::contains`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestOrigin {
    /// The scheme it came in on, when `http` or `https`.
    scheme: Option<crate::net::Scheme>,
    /// `scheme://host`, normalized without a default port; `None` without a `Host`, or with one
    /// that names no origin.
    origin: Option<String>,
}

impl RequestOrigin {
    /// The origin of `scheme` and `host`, normalized without a default port. A missing or
    /// unparsable `host` names no origin but keeps the scheme, which the connection (or a trusted
    /// proxy) gave, not the client.
    pub(crate) fn of(scheme: &str, host: Option<&str>) -> Self {
        let origin = host.and_then(|host| {
            normalize_origin(&format!("{scheme}://{host}"), OriginWildcard::Refused)
                .ok()
                .map(|origin| without_default_port(&origin).to_owned())
        });
        let scheme = if scheme.eq_ignore_ascii_case("https") {
            Some(crate::net::Scheme::Https)
        } else if scheme.eq_ignore_ascii_case("http") {
            Some(crate::net::Scheme::Http)
        } else {
            None
        };
        Self { scheme, origin }
    }

    /// Whether `origin` is this request's own: default ports compare equal to none. A request
    /// with no origin is nobody's.
    ///
    /// `origin` must already be in the normalized `Origin`-header form (`scheme://authority`,
    /// lowercase scheme and host, no path), as produced by [`normalize_origin`]. This method only
    /// strips a default port and compares; it does not parse, lowercase or otherwise normalize
    /// its input, so a raw or differently-cased string does not match. Pass header or user text
    /// through [`normalize_origin`] first.
    ///
    /// A comparison only, so the request's origin never becomes part of a URL:
    /// `aster_forge_auth`'s source check on a fresh install, its one reader.
    #[must_use]
    pub fn is(&self, origin: &str) -> bool {
        self.origin.as_deref() == Some(without_default_port(origin))
    }

    /// The scheme the request came in on (the listener's, or a trusted proxy's
    /// `X-Forwarded-Proto`), with or without a usable `Host`; `None` for a forwarded scheme other
    /// than `http` and `https`. What `aster_forge_auth`'s cookie transport decides a request's
    /// cookie attributes by.
    #[must_use]
    pub const fn scheme(&self) -> Option<crate::net::Scheme> {
        self.scheme
    }
}

/// The authority (`host[:port]`) of the normalized origin `origin`.
fn authority_of(origin: &str) -> Option<&str> {
    origin.split_once("://").map(|(_, authority)| authority)
}

/// `origin` without `:443` (`https`) or `:80` (`http`), as a URL's origin serializes.
fn without_default_port(origin: &str) -> &str {
    let default = if origin.starts_with("https://") {
        ":443"
    } else {
        ":80"
    };
    origin.strip_suffix(default).unwrap_or(origin)
}

/// The public site origins setting: concrete origins (no wildcard, path, query or fragment),
/// normalized, de-duplicated in the order given and stored as a JSON array of strings. Blank
/// entries are dropped; an empty value is refused (an empty list is stored as `[]`).
///
/// A product declares it as an `aster_forge_config::system::ConfigKey<PublicSiteOrigins>`, which checks a
/// saved value and reads the stored one; the stored form is the one the earlier normalizer wrote,
/// so existing rows parse as they are.
///
/// ```
/// use aster_forge_utils::url::PublicSiteOrigins;
///
/// let origins: PublicSiteOrigins =
///     r#"[" HTTPS://Forge.Example.com/ ", "", "https://forge.example.com"]"#.parse()?;
/// assert_eq!(origins.as_slice(), ["https://forge.example.com"]);
/// assert_eq!(origins.to_string(), r#"["https://forge.example.com"]"#);
/// # Ok::<(), aster_forge_utils::UtilsError>(())
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct PublicSiteOrigins(Vec<String>);

impl PublicSiteOrigins {
    /// The origins, in order.
    #[must_use]
    pub fn as_slice(&self) -> &[String] {
        &self.0
    }

    /// The origins, in order.
    #[must_use]
    pub fn into_vec(self) -> Vec<String> {
        self.0
    }

    /// Whether `origin` is one of these; default ports compare equal to none.
    ///
    /// `origin` must already be in the normalized `Origin`-header form (`scheme://authority`,
    /// lowercase scheme and host, no path), as produced by [`normalize_origin`]. This method only
    /// strips a default port and compares; it does not parse, lowercase or otherwise normalize
    /// its input, so a raw string with different case or a trailing slash does not match.
    /// `aster_forge_auth`'s source check and `aster_forge_middleware`'s CORS engine normalize the
    /// header first; any other caller must do the same.
    ///
    /// `aster_forge_auth`'s source check trusts exactly these once any is configured, and they
    /// are the CORS same-origin pass (`aster_forge_middleware`).
    #[must_use]
    pub fn contains(&self, origin: &str) -> bool {
        let origin = without_default_port(origin);
        self.0
            .iter()
            .any(|configured| without_default_port(configured) == origin)
    }

    /// The scheme of the configured origin at the host (and port) `request` came in on: its own
    /// origin when that is configured, else one configured with the other scheme at that host;
    /// `None` when none is (or the request named no host). `aster_forge_auth`'s cookie transport
    /// decides by it, so a configured `https` origin keeps `Secure` cookies when an untrusted
    /// proxy terminated TLS and the request reads as `http` (a real plain-HTTP visit then gets
    /// cookies its browser drops, which shows the misconfiguration).
    #[must_use]
    pub fn scheme_for(&self, request: &RequestOrigin) -> Option<crate::net::Scheme> {
        let own = request.origin.as_deref()?;
        let host = authority_of(own);
        self.0
            .iter()
            .find(|origin| without_default_port(origin) == own)
            .or_else(|| {
                self.0
                    .iter()
                    .find(|origin| authority_of(without_default_port(origin)) == host)
            })
            .map(|origin| {
                if origin.starts_with("https://") {
                    crate::net::Scheme::Https
                } else {
                    crate::net::Scheme::Http
                }
            })
    }

    /// The configured origin `request` names, else the first one; `None` when none is
    /// configured. Default ports compare equal to none (`https://a.test:443` is
    /// `https://a.test`). A `Host` that names no configured origin is never echoed: the answer is
    /// always one of these origins, as configured.
    ///
    /// ```
    /// use std::net::{IpAddr, Ipv4Addr};
    /// use aster_forge_utils::net::{OriginFields, Scheme, TrustedProxies};
    /// use aster_forge_utils::url::PublicSiteOrigins;
    ///
    /// let origins: PublicSiteOrigins =
    ///     r#"["https://drive.example.com", "http://192.168.1.10:8080"]"#.parse()?;
    /// let peer = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7));
    /// let request = |scheme, host| {
    ///     let fields = OriginFields {
    ///         scheme,
    ///         host: Some(host),
    ///         forwarded_proto: None,
    ///         forwarded_host: None,
    ///     };
    ///     TrustedProxies::default().request_origin(peer, fields)
    /// };
    /// let lan = origins.for_request(&request(Scheme::Http, "192.168.1.10:8080"));
    /// assert_eq!(lan.as_ref().map(|origin| origin.as_str()), Some("http://192.168.1.10:8080"));
    /// let forged = origins.for_request(&request(Scheme::Https, "evil.example"));
    /// assert_eq!(forged.as_ref().map(|origin| origin.as_str()), Some("https://drive.example.com"));
    /// assert_eq!(PublicSiteOrigins::default().for_request(&request(Scheme::Https, "a.test")), None);
    /// # Ok::<(), aster_forge_utils::UtilsError>(())
    /// ```
    #[must_use]
    pub fn for_request(&self, request: &RequestOrigin) -> Option<PublicOrigin> {
        self.0
            .iter()
            .find(|origin| request.origin.as_deref() == Some(without_default_port(origin)))
            .or_else(|| self.0.first())
            .map(|origin| PublicOrigin(origin.clone()))
    }
}

impl std::str::FromStr for PublicSiteOrigins {
    type Err = UtilsError;

    /// # Errors
    ///
    /// Returns [`UtilsError::InvalidUrl`] when the value is empty, is not a JSON array of strings,
    /// or an entry is not a concrete public-site origin.
    fn from_str(value: &str) -> Result<Self> {
        let entries = parse_public_site_origin_entries(value)?;
        normalize_public_site_origins(entries)
    }
}

/// Normalizes each entry the way `FromStr` does: trimmed, blank entries dropped, deduplicated in
/// the order given.
fn normalize_public_site_origins(entries: Vec<String>) -> Result<PublicSiteOrigins> {
    let mut origins = Vec::new();
    for origin in entries {
        if origin.trim().is_empty() {
            continue;
        }
        let normalized = normalize_public_site_origin(&origin)?;
        if !origins.contains(&normalized) {
            origins.push(normalized);
        }
    }
    Ok(PublicSiteOrigins(origins))
}

/// A list of origins built in code, as the stored setting holds it: each entry is normalized and
/// deduplicated in the order given, blank entries are dropped. An empty list is valid here,
/// unlike the empty JSON text `FromStr` refuses.
///
/// For the product's setting this is the direct path: a stored row parses through
/// [`FromStr`](std::str::FromStr), while a list already in hand (a runtime config, a test)
/// becomes the setting without a JSON round trip.
impl TryFrom<Vec<String>> for PublicSiteOrigins {
    type Error = UtilsError;

    /// # Errors
    ///
    /// Returns [`UtilsError::InvalidUrl`] when an entry is not a concrete public-site origin.
    fn try_from(entries: Vec<String>) -> Result<Self> {
        normalize_public_site_origins(entries)
    }
}

impl std::fmt::Display for PublicSiteOrigins {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // A list of strings always serializes.
        #[expect(
            clippy::map_err_ignore,
            reason = "`fmt::Error` carries no source, and a list of strings always serializes"
        )]
        let json = serde_json::to_string(&self.0).map_err(|_| std::fmt::Error)?;
        formatter.write_str(&json)
    }
}

/// Joins an origin and an application path.
#[must_use]
pub fn join_origin_and_path(base: &str, path: &str) -> String {
    let normalized_path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };

    format!("{base}{normalized_path}")
}

#[cfg(test)]
mod tests;
