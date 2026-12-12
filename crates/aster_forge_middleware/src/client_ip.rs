//! The client address of a request, resolved once by middleware.
//!
//! [`actix::ClientAddressMiddleware`] and [`axum::client_address`] resolve the request's
//! [`ClientAddress`](aster_forge_utils::net::ClientAddress) from its connection peer and the
//! trusted proxies the product configured at startup
//! ([`TrustedProxies::client_address`](aster_forge_utils::net::TrustedProxies::client_address)),
//! and store it in the request's extensions. Install it outermost: everything after it reads the
//! address from there.
//!
//! - Handlers extract it with the framework's own extension extractor: Actix
//!   `web::ReqData<ClientAddress>`, Axum `Extension<ClientAddress>`. Without the middleware the
//!   extraction fails (a 500), so a missing middleware is never a silent fallback.
//! - Other code reads `request.extensions().get::<ClientAddress>()`.
//! - The IP rate limiters ([`crate::rate_limit`]) key by it.
//!
//! The peer comes from the connection, never a header: Actix `HttpRequest::peer_addr`, Axum the
//! `ConnectInfo<SocketAddr>` that `into_make_service_with_connect_info::<SocketAddr>()` installs.
//! A request without a peer (a Unix socket, or Axum without connect info) is refused with a 500
//! and an ERROR: there is no client to bucket or audit, and one shared fallback address would put
//! every client into one rate-limit bucket and one backoff source.

#[cfg(feature = "actix")]
pub mod actix;
#[cfg(feature = "axum")]
pub mod axum;

/// The header a trusted proxy appends the client to.
const FORWARDED_FOR: &str = "x-forwarded-for";

/// The ERROR a request without a connection peer logs.
const NO_PEER: &str =
    "no connection peer: use TCP; on axum use into_make_service_with_connect_info";
