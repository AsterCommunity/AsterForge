//! The server's own origin: the product's configured one, else the request's own `Host`, never a
//! forwarding header.

use std::fmt;
use std::str::FromStr;

use http::Uri;
use http::uri::{Authority, Scheme};

#[cfg(any(feature = "actix", feature = "axum"))]
use crate::wire::headers::DavProtocolError;

/// The origin this server answers as: an `http` or `https` scheme and an authority.
///
/// It decides which absolute URIs name this server: an absolute `Destination`
/// ([RFC 4918 §10.3](https://www.rfc-editor.org/rfc/rfc4918#section-10.3)) and the tagged
/// resources of an `If` header (§10.4). Both transports take it the same way:
///
/// 1. The product's configured origin, parsed once (for example at startup) and passed to every
///    request. A product behind a proxy configures its public origin; one with several picks the
///    configured one for each request itself.
/// 2. Without one, the request's own target authority: the `:authority` of HTTP/2 or an
///    absolute-form target, else the one `Host` header
///    ([RFC 9110 §7.2](https://www.rfc-editor.org/rfc/rfc9110#section-7.2); a request without
///    one, with two, or with an invalid one is 400, as
///    [RFC 9112 §3.2](https://www.rfc-editor.org/rfc/rfc9112#section-3.2) requires). Its scheme
///    is the target's, else the connection's (`https` on a TLS listener, which only Actix
///    reports), else `http`.
///
/// `Forwarded` and `X-Forwarded-*` are never read: a client can send them, and RFC 7239 §8
/// ([Security Considerations](https://www.rfc-editor.org/rfc/rfc7239#section-8)) leaves trusting
/// them to configuration, which is the first rule.
///
/// ```
/// use aster_forge_webdav::wire::request::DavRequestOrigin;
/// let origin: DavRequestOrigin = "https://dav.example".parse().unwrap();
/// assert_eq!(origin.to_string(), "https://dav.example");
/// assert!("https://dav.example/webdav".parse::<DavRequestOrigin>().is_err());
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavRequestOrigin {
    scheme: Scheme,
    authority: Authority,
}

/// Why a configured origin was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DavRequestOriginError {
    /// The text is not an absolute URI with an authority.
    #[error("a WebDAV origin is an absolute URI such as https://dav.example")]
    Invalid,
    /// The scheme is neither `http` nor `https`.
    #[error("a WebDAV origin uses the http or https scheme")]
    Scheme,
    /// The URI has user information, a path, a query or a fragment: an origin is a scheme and an
    /// authority only ([RFC 6454 §4](https://www.rfc-editor.org/rfc/rfc6454#section-4)).
    #[error("a WebDAV origin has a scheme and a host only, without user, path or query")]
    NotAnOrigin,
}

impl FromStr for DavRequestOrigin {
    type Err = DavRequestOriginError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        #[expect(
            clippy::map_err_ignore,
            reason = "`InvalidUri` only says the text is no URI, which `Invalid` states"
        )]
        let uri: Uri = text.parse().map_err(|_| DavRequestOriginError::Invalid)?;
        let (Some(scheme), Some(authority)) = (uri.scheme(), uri.authority()) else {
            return Err(DavRequestOriginError::Invalid);
        };
        if *scheme != Scheme::HTTP && *scheme != Scheme::HTTPS {
            return Err(DavRequestOriginError::Scheme);
        }
        // `Uri` keeps a fragment out of the path; refuse it in the text itself.
        if authority.as_str().contains('@')
            || !matches!(uri.path(), "" | "/")
            || uri.query().is_some()
            || text.contains('#')
            || authority.host().is_empty()
        {
            return Err(DavRequestOriginError::NotAnOrigin);
        }
        Ok(Self {
            scheme: scheme.clone(),
            authority: authority.clone(),
        })
    }
}

impl fmt::Display for DavRequestOrigin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}://{}", self.scheme, self.authority)
    }
}

impl DavRequestOrigin {
    /// Reports whether an absolute URI's scheme and authority name this origin: the scheme and
    /// host compare without case and an absent port is the scheme's default
    /// ([RFC 9110 §4.2.3](https://www.rfc-editor.org/rfc/rfc9110#section-4.2.3)). User
    /// information never matches.
    pub(crate) fn names(&self, scheme: &str, authority: &Authority) -> bool {
        scheme.eq_ignore_ascii_case(self.scheme.as_str())
            && !authority.as_str().contains('@')
            && authority.host().eq_ignore_ascii_case(self.authority.host())
            && effective_port(scheme, authority)
                == effective_port(self.scheme.as_str(), &self.authority)
    }
}

fn effective_port(scheme: &str, authority: &Authority) -> Option<u16> {
    authority.port_u16().or_else(|| {
        if scheme.eq_ignore_ascii_case("http") {
            Some(80)
        } else if scheme.eq_ignore_ascii_case("https") {
            Some(443)
        } else {
            None
        }
    })
}

#[cfg(any(feature = "actix", feature = "axum"))]
/// The origin of one request, as the [`DavRequestOrigin`] rules give it: `configured` when there
/// is one, else the target's authority or the one `Host` header (`hosts`), with the target's
/// scheme, else `listener_scheme`, the scheme of the connection the request came in on.
pub(crate) fn request_origin<'h>(
    configured: Option<&DavRequestOrigin>,
    uri: &Uri,
    mut hosts: impl Iterator<Item = &'h [u8]>,
    listener_scheme: Scheme,
) -> Result<DavRequestOrigin, DavProtocolError> {
    if let Some(configured) = configured {
        return Ok(configured.clone());
    }
    let invalid = || DavProtocolError::bad_request("Missing or invalid Host header");
    // RFC 9112 §3.2: a request with more than one `Host` header field line is 400, even when an
    // absolute-form target names its own authority.
    let first_host = hosts.next();
    let repeated_host = hosts.next().is_some();
    let authority = if repeated_host {
        return Err(invalid());
    } else if let Some(authority) = uri.authority() {
        authority.clone()
    } else {
        let host = first_host.ok_or_else(invalid)?;
        #[expect(
            clippy::map_err_ignore,
            reason = "a bad `Host` is the fixed 400 message; `InvalidUri` only says it is no \
                      authority"
        )]
        Authority::try_from(host).map_err(|_| invalid())?
    };
    if authority.as_str().contains('@') || authority.host().is_empty() {
        return Err(invalid());
    }
    let scheme = match uri.scheme() {
        Some(scheme) if *scheme == Scheme::HTTP || *scheme == Scheme::HTTPS => scheme.clone(),
        Some(_) => return Err(DavProtocolError::bad_request("Invalid request URI")),
        None => listener_scheme,
    };
    Ok(DavRequestOrigin { scheme, authority })
}
