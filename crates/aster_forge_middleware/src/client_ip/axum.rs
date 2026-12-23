//! Axum: the client-address middleware.

use std::net::SocketAddr;

use aster_forge_utils::net::{OriginFields, Scheme, TrustedProxies};
use axum::{
    extract::{ConnectInfo, Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
};

use super::{
    FORWARDED_FOR, FORWARDED_HOST, FORWARDED_PROTO, FORWARDING_HEADERS, host::request_host,
    last_field,
};

/// The client-address middleware's configuration: the startup's trusted proxies, and the scheme
/// the server's listener speaks. Axum doesn't tell a handler whether its connection is TLS (an
/// origin-form HTTP/1.1 request's URI has no scheme), so the product says it once, here.
#[derive(Clone, Debug)]
pub struct ClientAddressConfig {
    trusted: TrustedProxies,
    scheme: Scheme,
}

impl ClientAddressConfig {
    /// `trusted` proxies in front of a listener speaking `scheme` ([`Scheme::Https`] when the
    /// server terminates TLS itself).
    #[must_use]
    pub const fn new(trusted: TrustedProxies, scheme: Scheme) -> Self {
        Self { trusted, scheme }
    }
}

/// Resolves the request's [`ClientAddress`](aster_forge_utils::net::ClientAddress) and
/// [`RequestOrigin`](aster_forge_utils::url::RequestOrigin) from its peer
/// (`ConnectInfo<SocketAddr>`), the listener's scheme, [request authority](crate::client_ip#request-authority)
/// and the trusted proxies, and stores them in the request's extensions. Only TCP listeners served with
/// `into_make_service_with_connect_info::<SocketAddr>()` are supported: without `ConnectInfo`
/// (a Unix-socket listener, or no connect info) the request is refused with a 500 and an ERROR.
///
/// ```ignore
/// let config = ClientAddressConfig::new(trusted_proxies, Scheme::Http);
/// router.layer(axum::middleware::from_fn_with_state(config, client_address))
/// ```
pub async fn client_address(
    State(config): State<ClientAddressConfig>,
    mut request: Request,
    next: Next,
) -> Response {
    let trusted = &config.trusted;
    let Some(peer) = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|peer| peer.0.ip())
    else {
        aster_forge_logging::error!(
            "no connection peer: Unix-socket listeners are not supported; listen on TCP (axum: into_make_service_with_connect_info)"
        );
        return http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let headers = request.headers();
    let Ok(host) = request_host(
        request.version(),
        request.uri().scheme_str(),
        request.uri().authority().map(http::uri::Authority::as_str),
        headers
            .get_all(http::header::HOST)
            .iter()
            .map(|value| value.to_str().ok()),
    ) else {
        return http::StatusCode::BAD_REQUEST.into_response();
    };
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
    // The listener's scheme, never the URI's (an absolute-form request names any scheme).
    let origin = trusted.request_origin(
        peer,
        OriginFields {
            scheme: config.scheme,
            host,
            forwarded_proto: field(FORWARDED_PROTO),
            forwarded_host: field(FORWARDED_HOST),
        },
    );
    trusted.warn_untrusted_forwarding(
        peer,
        FORWARDING_HEADERS
            .into_iter()
            .filter(|name| headers.contains_key(*name)),
    );
    request.extensions_mut().insert(address);
    request.extensions_mut().insert(origin);
    next.run(request).await
}
