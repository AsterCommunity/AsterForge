//! Axum: the client-address middleware.

use std::net::SocketAddr;

use aster_forge_utils::net::TrustedProxies;
use axum::{
    extract::{ConnectInfo, Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
};

use super::{FORWARDED_FOR, FORWARDED_HOST, FORWARDED_PROTO, last_field};

/// Resolves the request's [`ClientAddress`](aster_forge_utils::net::ClientAddress) and
/// [`RequestOrigin`](aster_forge_utils::url::RequestOrigin) from its peer
/// (`ConnectInfo<SocketAddr>`), scheme, `Host` and the trusted proxies, and stores them in the
/// request's extensions. Without `ConnectInfo` the request is refused with a 500 and an ERROR.
///
/// ```ignore
/// router.layer(axum::middleware::from_fn_with_state(trusted_proxies, client_address))
/// ```
pub async fn client_address(
    State(trusted): State<TrustedProxies>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(peer) = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|peer| peer.0.ip())
    else {
        aster_forge_logging::error!(
            "no connection peer: use TCP; on axum use into_make_service_with_connect_info"
        );
        return http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let headers = request.headers();
    let address = trusted.client_address(
        peer,
        headers
            .get_all(FORWARDED_FOR)
            .iter()
            .map(|value| value.to_str().ok()),
    );
    let field = |name| {
        last_field(
            headers
                .get_all(name)
                .iter()
                .map(|value| value.to_str().ok()),
        )
    };
    // The request's own scheme (a server request's URI carries one only when absolute) and host.
    let origin = trusted.request_origin(
        peer,
        request.uri().scheme_str().unwrap_or("http"),
        field(http::header::HOST.as_str())
            .or_else(|| request.uri().authority().map(http::uri::Authority::as_str)),
        field(FORWARDED_PROTO),
        field(FORWARDED_HOST),
    );
    request.extensions_mut().insert(address);
    request.extensions_mut().insert(origin);
    next.run(request).await
}
