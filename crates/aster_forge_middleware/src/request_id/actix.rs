//! Request id middleware.
//!
//! The middleware assigns a UUID v4 to every request, stores it in request
//! extensions, adds it to the `X-Request-ID` response header, and instruments
//! the downstream service call with a `request` span: the request id, the method and the matched
//! route pattern (`route`, `"unmatched"` when no resource matches), never the raw path, which can
//! carry tokens and identifiers. The span declares `account_id = _` for the product to record once
//! it has authenticated the request.

use actix_web::{
    Error, HttpMessage,
    dev::{Service, ServiceRequest, ServiceResponse, Transform, forward_ready},
    http::header::{HeaderName, HeaderValue},
};
use aster_forge_logging::Instrument;
use futures::future::{LocalBoxFuture, Ready, ok};

use crate::request_id::{REQUEST_ID_HEADER, RequestId};
use std::rc::Rc;

/// Actix middleware that creates and propagates request ids.
pub struct RequestIdMiddleware;

impl<S, B> Transform<S, ServiceRequest> for RequestIdMiddleware
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: 'static,
{
    type Response = ServiceResponse<B>;
    type Error = Error;
    type InitError = ();
    type Transform = RequestIdService<S>;
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ok(RequestIdService {
            service: Rc::new(service),
        })
    }
}

/// Service wrapper installed by [`RequestIdMiddleware`].
pub struct RequestIdService<S> {
    service: Rc<S>,
}

impl<S, B> Service<ServiceRequest> for RequestIdService<S>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: 'static,
{
    type Response = ServiceResponse<B>;
    type Error = Error;
    type Future = LocalBoxFuture<'static, Result<Self::Response, Self::Error>>;

    forward_ready!(service);

    fn call(&self, req: ServiceRequest) -> Self::Future {
        let svc = self.service.clone();
        let request_id = RequestId::generate();

        // The method and route are evaluated only when the span is enabled: `match_pattern`
        // allocates, and a disabled span must cost nothing per request.
        let span = aster_forge_logging::span!(
            INFO,
            "request",
            request_id = %request_id,
            method = req.method().as_str(),
            route = req.match_pattern().as_deref().unwrap_or("unmatched"),
            account_id = _,
        );

        req.extensions_mut().insert(request_id.clone());

        Box::pin(
            async move {
                let mut resp = svc.call(req).await?;

                if let Ok(val) = HeaderValue::from_str(request_id.as_str()) {
                    resp.headers_mut()
                        .insert(HeaderName::from_static(REQUEST_ID_HEADER), val);
                }

                Ok(resp)
            }
            .instrument(span),
        )
    }
}

#[cfg(test)]
#[expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
mod tests {
    use super::RequestIdMiddleware;
    use crate::request_id::RequestId;
    use actix_web::{HttpMessage, HttpResponse, http::header, test, web};

    #[actix_web::test]
    async fn request_id_is_stored_and_returned() {
        let app = test::init_service(actix_web::App::new().wrap(RequestIdMiddleware).route(
            "/",
            web::get().to(|req: actix_web::HttpRequest| async move {
                let request_id = req
                    .extensions()
                    .get::<RequestId>()
                    .map(|value| value.as_str().to_owned())
                    .unwrap_or_default();
                HttpResponse::Ok().body(request_id)
            }),
        ))
        .await;

        let request = test::TestRequest::get().uri("/").to_request();
        let response = test::call_service(&app, request).await;
        let header_value = response
            .headers()
            .get(header::HeaderName::from_static("x-request-id"))
            .expect("request id header should be present")
            .to_str()
            .expect("request id should be ASCII")
            .to_string();

        let body = test::read_body(response).await;
        assert_eq!(body.as_ref(), header_value.as_bytes());
    }

    #[actix_web::test]
    async fn the_request_span_records_the_route_pattern_never_the_raw_path() {
        let app = test::init_service(actix_web::App::new().wrap(RequestIdMiddleware).route(
            "/items/{id}",
            web::get().to(|| async {
                aster_forge_logging::record!(
                    aster_forge_logging::Span::current(),
                    account_id = 7_i64
                );
                aster_forge_logging::debug!("handled");
                HttpResponse::Ok().finish()
            }),
        ))
        .await;
        let logs = aster_forge_logging::test_support::CapturedLogs::new();
        let request = test::TestRequest::get()
            .uri("/items/canary-token?code=canary-code")
            .to_request();
        let response = logs.capture_future(test::call_service(&app, request)).await;
        assert!(response.status().is_success());

        let events = logs.events();
        let handled = events
            .iter()
            .find(|event| event.message == "handled")
            .unwrap();
        let span = &handled.spans[0];
        assert_eq!(span.name, "request");
        let field = |name| {
            span.fields
                .iter()
                .find(|(field, _)| *field == name)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(field("method"), Some("GET"));
        assert_eq!(field("route"), Some("/items/{id}"));
        assert_eq!(field("account_id"), Some("7"));
        assert!(field("request_id").is_some());
        assert!(!logs.text().contains("canary"));
    }
}
