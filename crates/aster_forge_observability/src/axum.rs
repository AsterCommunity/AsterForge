//! Injectable Prometheus route. Products own its path, the provider they inject and the
//! authentication layered over it, as with the Actix resource.

/// Builds an Axum router that serves the injected provider's Prometheus snapshot at `path` with
/// `no-store` cache headers, the Axum twin of `actix::prometheus_resource` (feature `actix`).
/// The provider comes from an `axum::Extension<MetricsProvider>` the product layers on (the Axum
/// counterpart of Actix `app_data`), for example
/// `prometheus_router("/metrics").layer(axum::Extension(provider))`; this route reads no global
/// state. Without it the route answers `503`, as does a failed export. Products layer
/// authentication over the router so it runs before this handler.
#[cfg(feature = "prometheus")]
pub fn prometheus_router(path: &str) -> axum::Router {
    axum::Router::new().route(path, axum::routing::get(prometheus_metrics))
}

#[cfg(feature = "prometheus")]
async fn prometheus_metrics(
    provider: Option<axum::Extension<aster_forge_metrics::MetricsProvider>>,
) -> axum::response::Response {
    use axum::{
        http::{StatusCode, header},
        response::IntoResponse,
    };
    let Some(axum::Extension(provider)) = provider else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CACHE_CONTROL, "no-store")],
            "metrics provider is unavailable",
        )
            .into_response();
    };
    match provider
        .export_prometheus(std::time::Duration::from_secs(5))
        .await
    {
        Ok(body) => (
            StatusCode::OK,
            [
                (
                    header::CONTENT_TYPE,
                    "text/plain; version=0.0.4; charset=utf-8",
                ),
                (header::CACHE_CONTROL, "no-store"),
            ],
            body,
        )
            .into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CACHE_CONTROL, "no-store")],
            "metrics export is unavailable",
        )
            .into_response(),
    }
}

#[cfg(all(test, feature = "prometheus"))]
mod tests {
    use super::*;
    use aster_forge_metrics::{MetricDescriptor, MetricsProvider, ProductCounter};
    use axum::{
        body::Body,
        http::{Request, StatusCode, header},
    };
    use tower::ServiceExt;

    /// The same contract as the Actix resource: the product's path, `503` without an injected
    /// provider, the exposition with `no-store` once injected, `503` after shutdown.
    #[tokio::test]
    async fn injected_axum_endpoint_preserves_format_status_and_provider_isolation() {
        let response = prometheus_router("/metrics")
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(&body[..], b"metrics provider is unavailable");

        let provider = MetricsProvider::builder()
            .with_prometheus()
            .unwrap()
            .build()
            .unwrap();
        let handle = provider
            .register_batch(&[
                MetricDescriptor::counter("test", "requests", "Requests.", &[])
                    .with_unit("{request}"),
            ])
            .unwrap()
            .remove(0);
        ProductCounter::from_handle(handle)
            .unwrap()
            .bind(&[])
            .inc(3);
        let router = prometheus_router("/custom").layer(axum::Extension(provider.clone()));
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/custom")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/plain; version=0.0.4; charset=utf-8"
        );
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert!(
            String::from_utf8(body.to_vec())
                .unwrap()
                .contains("test_requests_total 3")
        );
        provider
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .unwrap();
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/custom")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    }
}
