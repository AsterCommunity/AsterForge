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

#[cfg(feature = "actix")]
pub mod actix;
#[cfg(feature = "axum")]
pub mod axum;

/// The header a trusted proxy appends the client to.
#[cfg(any(feature = "actix", feature = "axum"))]
const FORWARDED_FOR: &str = "x-forwarded-for";

/// The headers a trusted proxy names the client's scheme and host in.
#[cfg(any(feature = "actix", feature = "axum"))]
const FORWARDED_PROTO: &str = "x-forwarded-proto";
#[cfg(any(feature = "actix", feature = "axum"))]
const FORWARDED_HOST: &str = "x-forwarded-host";

/// The last of a header's `fields` (each `None` when not text).
#[cfg(any(feature = "actix", feature = "axum"))]
fn last_field<'h>(fields: impl Iterator<Item = Option<&'h str>>) -> Option<&'h str> {
    fields.last().flatten()
}
