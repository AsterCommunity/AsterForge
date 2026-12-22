//! The client address and origin of a request, resolved once by middleware.
//!
//! [`actix::ClientAddressMiddleware`] and [`axum::client_address`] resolve the request's
//! [`ClientAddress`](aster_forge_utils::net::ClientAddress) and
//! [`RequestOrigin`](aster_forge_utils::url::RequestOrigin) from its connection (peer, scheme,
//! `Host`) and the trusted proxies the product configured at startup
//! ([`TrustedProxies::client_address`](aster_forge_utils::net::TrustedProxies::client_address),
//! [`TrustedProxies::request_origin`](aster_forge_utils::net::TrustedProxies::request_origin)):
//! `X-Forwarded-For`, `X-Forwarded-Proto` and `X-Forwarded-Host` count only from a trusted
//! peer. Both go into the request's extensions. Install it outermost: everything after it reads
//! them from there.
//!
//! - Handlers extract them with the framework's own extension extractor: Actix
//!   `web::ReqData<ClientAddress>` / `web::ReqData<RequestOrigin>`, Axum
//!   `Extension<ClientAddress>` / `Extension<RequestOrigin>`. Without the middleware the
//!   extraction fails (a 500), so a missing middleware is never a silent fallback. Never build a
//!   request origin from the framework's connection info (Actix `ConnectionInfo` honours
//!   forwarded headers from any client).
//! - Other code reads `request.extensions().get::<ClientAddress>()`.
//! - The IP rate limiters ([`crate::rate_limit`]) key by it.
//!
//! The peer comes from the connection, never a header: Actix `HttpRequest::peer_addr`, Axum the
//! `ConnectInfo<SocketAddr>` that `into_make_service_with_connect_info::<SocketAddr>()` installs.
//! Unix-socket listeners are not supported. A request without a peer (a Unix socket, or Axum
//! without connect info) is refused with a 500 and an ERROR: there is no client to bucket or
//! audit, and one shared fallback address would put every client into one rate-limit bucket and
//! one backoff source.
//!
//! # A proxy missing from `trusted_proxies`
//!
//! The list defaults to empty, which is right for a direct deployment and silently wrong behind
//! a reverse proxy or CDN: every client then resolves to the proxy's address and shares its
//! rate-limit bucket. The first request whose peer is not a trusted proxy but which carries
//! `X-Forwarded-For`, `Forwarded`, `X-Forwarded-Proto` or `X-Forwarded-Host` logs one WARN
//! ([`TrustedProxies::warn_untrusted_forwarding`](aster_forge_utils::net::TrustedProxies::warn_untrusted_forwarding)):
//! the headers are ignored and the client address is the peer; add the proxy's addresses to
//! `trusted_proxies` and have the proxy send `X-Forwarded-For` (`Forwarded` is never read). It
//! names the headers present (never their values) and the peer's class (`peer_scope`: loopback,
//! private or public; `peer_ip_version`), never the address. Only the direct peer is checked: a
//! hop missing from the list in front of a trusted proxy is not detected. It is
//! logged once per trusted proxy list (its clones share it, so once per process for a list
//! parsed at startup), never per request. A client that sends such headers to a direct
//! deployment triggers the one line at most.

#[cfg(feature = "actix")]
pub mod actix;
#[cfg(feature = "axum")]
pub mod axum;

/// The header a trusted proxy appends the client to.
#[cfg(any(feature = "actix", feature = "axum"))]
const FORWARDED_FOR: &str = "x-forwarded-for";

/// RFC 7239's header, never read: only noticed, for the warning below.
#[cfg(any(feature = "actix", feature = "axum"))]
const FORWARDED: &str = "forwarded";

/// The headers a trusted proxy names the client's scheme and host in.
#[cfg(any(feature = "actix", feature = "axum"))]
const FORWARDED_PROTO: &str = "x-forwarded-proto";
#[cfg(any(feature = "actix", feature = "axum"))]
const FORWARDED_HOST: &str = "x-forwarded-host";

/// The forwarding headers whose presence from an untrusted peer suggests a proxy missing from
/// `trusted_proxies` ([`TrustedProxies::warn_untrusted_forwarding`](aster_forge_utils::net::TrustedProxies::warn_untrusted_forwarding)):
/// the three the middleware reads, and `Forwarded` (RFC 7239), which it never reads but which a
/// proxy may send instead.
#[cfg(any(feature = "actix", feature = "axum"))]
const FORWARDING_HEADERS: [&str; 4] = [FORWARDED_FOR, FORWARDED, FORWARDED_PROTO, FORWARDED_HOST];

/// The last of a header's `fields` (each `None` when not text).
#[cfg(any(feature = "actix", feature = "axum"))]
fn last_field<'h>(fields: impl Iterator<Item = Option<&'h str>>) -> Option<&'h str> {
    fields.last().flatten()
}

/// Why a request cannot name one host: it carries more than one `Host` header field line.
#[cfg(any(feature = "actix", feature = "axum"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MultipleHostHeaders;

/// The host a request names: its target authority (the HTTP/2 `:authority` or an absolute-form
/// request target, which RFC 9112 §3.2.2 requires an origin server to use instead of any `Host`
/// header), else its single `Host` header. More than one `Host` header field line is refused
/// (RFC 9112 §3.2 requires a 400 response).
#[cfg(any(feature = "actix", feature = "axum"))]
fn request_host<'h>(
    authority: Option<&'h str>,
    mut host_fields: impl Iterator<Item = Option<&'h str>>,
) -> Result<Option<&'h str>, MultipleHostHeaders> {
    let first = host_fields.next();
    if host_fields.next().is_some() {
        return Err(MultipleHostHeaders);
    }
    Ok(authority.or(first.flatten()))
}
