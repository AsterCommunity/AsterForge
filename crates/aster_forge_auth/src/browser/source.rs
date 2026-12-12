//! Where a cookie-authenticated request may come from, and its double-submit token (moved from
//! `aster_forge_middleware::csrf`, #734). Framework-free: the product passes the request's header
//! values as they are ([`super::BrowserRequest`]).

use rand::RngExt as _;

use super::BrowserRefusal;

const MAX_REQUEST_SCHEME_LEN: usize = 16;
const MAX_REQUEST_HOST_LEN: usize = 512;
const MAX_REFERER_AUTHORITY_LEN: usize = MAX_REQUEST_HOST_LEN + 16;
const MAX_SOURCE_HEADER_LEN: usize = 2048;
const MAX_SEC_FETCH_SITE_LEN: usize = 64;

/// Whether a request must name its source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestSourceMode {
    /// A request without `Origin`, `Referer` or `Sec-Fetch-Site` passes; one that names a source
    /// must name a trusted one. The check of every cookie-authenticated unsafe request.
    OptionalWhenPresent,
    /// The request must name a trusted source: a sign-in form, a step of the external sign-in.
    Required,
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
    /// the public origin); it never lets a foreign origin through.
    RequestHost,
}

/// A refused check: the product's answer, and a fixed reason for the DEBUG log (never a header
/// value or a token).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Refused {
    pub(crate) refusal: BrowserRefusal,
    reason: &'static str,
}

impl Refused {
    const fn new(refusal: BrowserRefusal, reason: &'static str) -> Self {
        Self { refusal, reason }
    }

    /// Logs the refusal at DEBUG, by its reason only, and gives the product's answer.
    pub(crate) fn logged(self) -> BrowserRefusal {
        aster_forge_logging::debug!(reason = self.reason, "a browser request was refused");
        self.refusal
    }
}

/// Whether `method` can mutate state: anything but the safe methods of RFC 9110 §9.2.1 (`GET`,
/// `HEAD`, `OPTIONS`, `TRACE`).
pub(crate) fn is_unsafe(method: &str) -> bool {
    !matches!(method, "GET" | "HEAD" | "OPTIONS" | "TRACE")
}

/// A fresh URL-safe CSRF token: 256 random bits.
pub(crate) fn new_csrf_token() -> String {
    use base64::Engine as _;

    let mut bytes = [0_u8; 32];
    rand::rng().fill(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// The double-submit check: the CSRF cookie and the header the page's script copied it into are
/// both present and equal, compared in constant time.
pub(crate) fn check_token(cookie: Option<&str>, header: Option<&str>) -> Result<(), Refused> {
    let cookie = cookie.ok_or(Refused::new(
        BrowserRefusal::CsrfMissing,
        "csrf_cookie_missing",
    ))?;
    let header = header
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or(Refused::new(
            BrowserRefusal::CsrfMissing,
            "csrf_header_missing",
        ))?;
    // Issued token lengths are public. Compare the secret bytes in constant time.
    if !aster_forge_crypto::constant_time_eq(header.as_bytes(), cookie.as_bytes()) {
        return Err(Refused::new(
            BrowserRefusal::CsrfInvalid,
            "csrf_token_invalid",
        ));
    }
    Ok(())
}

/// Checks a request's `Origin`, `Referer` and `Sec-Fetch-Site` values (`None` when absent) against
/// the service's own origin and the further trusted ones; `request_host` is the host the request
/// arrived with (its `Host` header, or the URI authority).
pub(crate) fn check_source(
    headers: SourceHeaders<'_>,
    own_origin: &OwnOrigin,
    trusted_origins: &[String],
    request_host: Option<&str>,
    mode: RequestSourceMode,
) -> Result<(), Refused> {
    let trusted = match own_origin {
        OwnOrigin::Configured { scheme, host } => Some((request_origin(scheme, host)?, None)),
        OwnOrigin::RequestHost => match request_host {
            Some(host) => Some((
                request_origin("https", host)?,
                Some(request_origin("http", host)?),
            )),
            // No host to compare: only the trusted origins are.
            None => None,
        },
    };
    let (own, other_scheme) = trusted.unwrap_or_default();
    let mut trusted_origins = std::borrow::Cow::Borrowed(trusted_origins);
    if let Some(other) = other_scheme {
        trusted_origins.to_mut().push(other);
    }
    check_headers(headers, &own, &trusted_origins, mode)
}

/// A request's source headers, as it carries them.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SourceHeaders<'a> {
    pub(crate) origin: Option<&'a str>,
    pub(crate) referer: Option<&'a str>,
    pub(crate) sec_fetch_site: Option<&'a str>,
}

fn check_headers(
    headers: SourceHeaders<'_>,
    request_origin: &str,
    trusted_origins: &[String],
    mode: RequestSourceMode,
) -> Result<(), Refused> {
    let fetch_site = source_header_value(
        headers.sec_fetch_site,
        MAX_SEC_FETCH_SITE_LEN,
        "sec_fetch_site_too_long",
    )?
    .map(str::to_ascii_lowercase);
    if fetch_site.as_ref().is_some_and(|value| !value.is_ascii()) {
        return Err(malformed("sec_fetch_site_invalid"));
    }
    if let Some("cross-site" | "none") = fetch_site.as_deref() {
        return Err(untrusted("sec_fetch_site_untrusted"));
    }
    let same_site_fetch = fetch_site.as_deref() == Some("same-site");

    if let Some(origin) =
        source_header_value(headers.origin, MAX_SOURCE_HEADER_LEN, "origin_too_long")?
            .map(|value| normalize_origin(value, "origin_invalid"))
            .transpose()?
    {
        if origin_is_trusted(&origin, request_origin, trusted_origins) {
            return Ok(());
        }
        return Err(untrusted("origin_untrusted"));
    }

    if let Some(referer) = trimmed_header_value(headers.referer) {
        let referer_origin = origin_from_url(referer)?;
        if origin_is_trusted(&referer_origin, request_origin, trusted_origins) {
            return Ok(());
        }
        return Err(untrusted("referer_untrusted"));
    }

    if same_site_fetch {
        return Err(untrusted("same_site_without_origin"));
    }

    match mode {
        RequestSourceMode::OptionalWhenPresent => Ok(()),
        RequestSourceMode::Required => Err(untrusted("source_missing")),
    }
}

const fn untrusted(reason: &'static str) -> Refused {
    Refused::new(BrowserRefusal::UntrustedSource, reason)
}

const fn malformed(reason: &'static str) -> Refused {
    Refused::new(BrowserRefusal::MalformedSource, reason)
}

/// A bounded, normalized origin from product-trusted scheme and host values.
fn request_origin(scheme: &str, host: &str) -> Result<String, Refused> {
    ensure_value_len(scheme, MAX_REQUEST_SCHEME_LEN, "request_scheme_too_long")?;
    ensure_value_len(host, MAX_REQUEST_HOST_LEN, "request_host_too_long")?;
    normalize_origin(&format!("{scheme}://{host}"), "request_host_invalid")
}

fn normalize_origin(origin: &str, reason: &'static str) -> Result<String, Refused> {
    aster_forge_utils::url::normalize_origin(
        origin,
        aster_forge_utils::url::OriginWildcard::Refused,
    )
    .map_err(|_error| malformed(reason))
}

fn origin_is_trusted(origin: &str, request_origin: &str, trusted_origins: &[String]) -> bool {
    origin == request_origin || trusted_origins.iter().any(|allowed| allowed == origin)
}

fn source_header_value<'a>(
    value: Option<&'a str>,
    max_len: usize,
    reason: &'static str,
) -> Result<Option<&'a str>, Refused> {
    let Some(value) = trimmed_header_value(value) else {
        return Ok(None);
    };
    ensure_value_len(value, max_len, reason)?;
    Ok(Some(value))
}

fn trimmed_header_value(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn ensure_value_len(value: &str, max_len: usize, reason: &'static str) -> Result<(), Refused> {
    if value.len() > max_len {
        return Err(malformed(reason));
    }
    Ok(())
}

fn origin_from_url(url: &str) -> Result<String, Refused> {
    let (scheme, rest) = url.split_once("://").ok_or(malformed("referer_invalid"))?;
    ensure_value_len(scheme, MAX_REQUEST_SCHEME_LEN, "referer_scheme_too_long")?;
    let authority = rest
        .split_once(['/', '?', '#'])
        .map_or(rest, |(authority, _)| authority);
    ensure_value_len(
        authority,
        MAX_REFERER_AUTHORITY_LEN,
        "referer_authority_too_long",
    )?;
    normalize_origin(
        &format!("{}://{}", scheme.to_ascii_lowercase(), authority),
        "referer_invalid",
    )
}

#[cfg(test)]
mod tests;
