//! Actix: the client-address middleware.

use actix_web::{
    Error, HttpMessage, HttpResponse,
    dev::{Service, ServiceRequest, ServiceResponse, Transform, forward_ready},
    error::InternalError,
    http::Version,
};
use aster_forge_utils::net::{OriginFields, Scheme, TrustedProxies};
use futures::future::{Either, Ready, err, ok};

use super::{
    FORWARDED_FOR, FORWARDED_HOST, FORWARDED_PROTO, FORWARDING_HEADERS, host::request_host,
    last_field,
};

/// Resolves each request's [`ClientAddress`](aster_forge_utils::net::ClientAddress) and
/// [`RequestOrigin`](aster_forge_utils::url::RequestOrigin) from its peer, scheme, request
/// authority and `trusted`, and stores them in the request's extensions. See the
/// [authority and refusal rules](crate::client_ip#request-authority). `trusted` is validated when parsed
/// ([`TrustedProxies::parse`] or the configuration's deserialization).
///
/// ```ignore
/// App::new().wrap(ClientAddressMiddleware::new(config.trusted_proxies.clone()))
/// ```
pub struct ClientAddressMiddleware {
    trusted: TrustedProxies,
}

impl ClientAddressMiddleware {
    /// The middleware for the startup's trusted proxies.
    #[must_use]
    pub const fn new(trusted: TrustedProxies) -> Self {
        Self { trusted }
    }
}

impl<S, B> Transform<S, ServiceRequest> for ClientAddressMiddleware
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error>,
{
    type Response = ServiceResponse<B>;
    type Error = Error;
    type InitError = ();
    type Transform = ClientAddressService<S>;
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ok(ClientAddressService {
            service,
            trusted: self.trusted.clone(),
        })
    }
}

/// Service wrapper installed by [`ClientAddressMiddleware`].
pub struct ClientAddressService<S> {
    service: S,
    trusted: TrustedProxies,
}

impl<S, B> Service<ServiceRequest> for ClientAddressService<S>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error>,
{
    type Response = ServiceResponse<B>;
    type Error = Error;
    type Future = Either<S::Future, Ready<Result<Self::Response, Self::Error>>>;

    forward_ready!(service);

    fn call(&self, request: ServiceRequest) -> Self::Future {
        let Some(peer) = request.peer_addr() else {
            aster_forge_logging::error!(
                "no connection peer: Unix-socket listeners are not supported; listen on TCP (axum: into_make_service_with_connect_info)"
            );
            return Either::Right(err(InternalError::from_response(
                "no connection peer",
                HttpResponse::InternalServerError().finish(),
            )
            .into()));
        };
        let headers = request.headers();
        // Actix uses http 0.2; the shared code and Axum use http 1.
        let version = match request.version() {
            Version::HTTP_09 => http::Version::HTTP_09,
            Version::HTTP_10 => http::Version::HTTP_10,
            Version::HTTP_2 => http::Version::HTTP_2,
            Version::HTTP_3 => http::Version::HTTP_3,
            _ => http::Version::HTTP_11,
        };
        let Ok(host) = request_host(
            version,
            request.uri().scheme_str(),
            request
                .uri()
                .authority()
                .map(actix_web::http::uri::Authority::as_str),
            headers.get_all("host").map(|value| value.to_str().ok()),
        ) else {
            return Either::Right(err(InternalError::from_response(
                "invalid request host",
                HttpResponse::BadRequest().finish(),
            )
            .into()));
        };
        let address = self.trusted.client_address(
            peer.ip(),
            headers
                .get_all(FORWARDED_FOR)
                .map(|value| value.to_str().ok()),
        );
        let field = |name| last_field(headers.get_all(name).map(|value| value.to_str().ok()));
        // The connection's own scheme and host, never `ConnectionInfo` (which reads forwarded
        // headers from any client).
        // The listener's scheme: actix marks the app config secure when the server terminates
        // TLS itself (`bind_rustls` and the like).
        let origin = self.trusted.request_origin(
            peer.ip(),
            OriginFields {
                scheme: if request.app_config().secure() {
                    Scheme::Https
                } else {
                    Scheme::Http
                },
                host,
                forwarded_proto: field(FORWARDED_PROTO),
                forwarded_host: field(FORWARDED_HOST),
            },
        );
        self.trusted.warn_untrusted_forwarding(
            peer.ip(),
            FORWARDING_HEADERS
                .into_iter()
                .filter(|name| headers.contains_key(*name)),
        );
        request.extensions_mut().insert(address);
        request.extensions_mut().insert(origin);
        Either::Left(self.service.call(request))
    }
}
