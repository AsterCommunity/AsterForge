//! Axum request-id adapter.
use aster_forge_logging::Instrument;
use axum::{
    extract::{MatchedPath, Request},
    middleware::Next,
    response::Response,
};
use http::header::{HeaderName, HeaderValue};

use crate::request_id::{REQUEST_ID_HEADER, RequestId};

/// Generates a new UUID v4 per request, ignoring inbound IDs, and returns it in the response.
///
/// The `request` span records the request id, the method and the matched route pattern
/// (`route`, from axum's `MatchedPath`; `"unmatched"` without one), never the raw path, which can
/// carry tokens and identifiers. It declares `account_id = _` for the product to record once it
/// has authenticated the request.
pub async fn request_id(request: Request, next: Next) -> Response {
    let request_id = RequestId::generate();
    // The method and route are borrowed and evaluated only when the span is enabled.
    let span = aster_forge_logging::span!(
        INFO,
        "request",
        request_id = %request_id,
        method = request.method().as_str(),
        route = request
            .extensions()
            .get::<MatchedPath>()
            .map_or("unmatched", MatchedPath::as_str),
        account_id = _,
    );
    let mut request = request;
    request.extensions_mut().insert(request_id.clone());
    let mut response = next.run(request).instrument(span).await;
    if let Ok(value) = HeaderValue::from_str(request_id.as_str()) {
        response
            .headers_mut()
            .insert(HeaderName::from_static(REQUEST_ID_HEADER), value);
    }
    response
}

#[cfg(test)]
#[expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
mod tests {
    use super::*;
    use axum::{
        Extension, Router,
        body::{Body, to_bytes},
        middleware,
        response::IntoResponse,
        routing::get,
    };
    use http::{Request as HttpRequest, StatusCode};
    use tower::ServiceExt;

    #[tokio::test]
    async fn generates_stores_and_returns_unique_ids_for_success_and_failure() {
        let router = Router::new()
            .route(
                "/",
                get(|Extension(id): Extension<RequestId>| async move {
                    let mut response =
                        (StatusCode::BAD_REQUEST, id.as_str().to_owned()).into_response();
                    response
                        .headers_mut()
                        .insert("x-request-id", HeaderValue::from_static("downstream-id"));
                    response
                }),
            )
            .layer(middleware::from_fn(request_id));
        let mut ids = Vec::new();
        for inbound in [
            None,
            Some("untrusted-id"),
            Some("11111111-1111-4111-8111-111111111111"),
        ] {
            let mut request = HttpRequest::builder();
            if let Some(inbound) = inbound {
                request = request.header("x-request-id", inbound);
            }
            let response = router
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let id = response.headers()["x-request-id"]
                .to_str()
                .unwrap()
                .to_string();
            assert_eq!(uuid::Uuid::parse_str(&id).unwrap().get_version_num(), 4);
            assert_ne!(Some(id.as_str()), inbound);
            assert_eq!(
                to_bytes(response.into_body(), 4096).await.unwrap().as_ref(),
                id.as_bytes()
            );
            ids.push(id);
        }
        assert_ne!(ids[0], ids[1]);
        assert_ne!(ids[1], ids[2]);
    }

    #[tokio::test]
    async fn the_request_span_records_the_route_pattern_never_the_raw_path() {
        let router = Router::new()
            .route(
                "/items/{id}",
                get(|| async {
                    aster_forge_logging::record!(
                        aster_forge_logging::Span::current(),
                        account_id = 7_i64
                    );
                    aster_forge_logging::debug!("handled");
                    "ok"
                }),
            )
            .layer(middleware::from_fn(request_id));
        let logs = aster_forge_logging::test_support::CapturedLogs::new();
        let response = logs
            .capture_future(
                router.oneshot(
                    HttpRequest::builder()
                        .uri("/items/canary-token?code=canary-code")
                        .body(Body::empty())
                        .unwrap(),
                ),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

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
