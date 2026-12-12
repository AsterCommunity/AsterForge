//! Axum: the client-address middleware.

use std::net::SocketAddr;

use aster_forge_utils::net::TrustedProxies;
use axum::{
    extract::{ConnectInfo, Request, State},
    middleware::Next,
    response::Response,
};

use super::FORWARDED_FOR;

/// Resolves the request's [`ClientAddress`](aster_forge_utils::net::ClientAddress) from its peer
/// (`ConnectInfo<SocketAddr>`) and the trusted proxies, and stores it in the request's
/// extensions.
///
/// ```ignore
/// router.layer(axum::middleware::from_fn_with_state(trusted_proxies, client_address))
/// ```
pub async fn client_address(
    State(trusted): State<TrustedProxies>,
    mut request: Request,
    next: Next,
) -> Response {
    let address = trusted.client_address(
        request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|peer| peer.0.ip()),
        request
            .headers()
            .get_all(FORWARDED_FOR)
            .iter()
            .map(|value| value.to_str().ok()),
    );
    request.extensions_mut().insert(address);
    next.run(request).await
}
