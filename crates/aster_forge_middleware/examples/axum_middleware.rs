//! Run with --no-default-features --features axum (optionally add metrics).
use aster_forge_cache::GcraLimitConfig;
use aster_forge_cache::{
    CacheBackendFailurePolicy, CacheConfig, CacheMetrics, GcraFallback, GcraLimiter,
    RedisEvictionPolicy, create_cache,
};
use aster_forge_middleware::client_ip::axum::{ClientAddressConfig, client_address};
use aster_forge_middleware::cors::axum::{RuntimeCorsConfig, runtime_cors};
use aster_forge_middleware::cors::{
    CorsAllowedOrigins, CorsMiddlewareErrorKind, RuntimeCorsPolicy,
};
use aster_forge_middleware::csrf::axum::{CsrfConfig, csrf};
use aster_forge_middleware::csrf::{CsrfTokenNames, RequestSourceMode};
use aster_forge_middleware::csrf::{OwnOrigin, RequestSourcePolicy};
use aster_forge_middleware::rate_limit::axum::{IpRateLimitConfig, ip_rate_limit};
use aster_forge_middleware::rate_limit::{RateLimitMetrics, RateLimitTier};
use aster_forge_middleware::request_id::axum::request_id;
use aster_forge_middleware::security_headers::axum::security_headers;
use aster_forge_utils::{
    net::{Scheme, TrustedProxies},
    reverse_dns::ReverseDns,
};
use axum::{Router, middleware, response::IntoResponse, routing::get};
use http::{HeaderValue, StatusCode};
use std::{
    net::SocketAddr,
    num::{NonZeroU32, NonZeroU64},
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let source = RequestSourcePolicy {
        own_origin: OwnOrigin::Configured {
            scheme: "http".into(),
            host: "127.0.0.1:3000".into(),
        },
        public_site_origins: vec!["http://localhost:5173".into()],
        mode: RequestSourceMode::Required,
    };
    let csrf_config = CsrfConfig::new(
        CsrfTokenNames::new("example_csrf", "X-Example-CSRF")?,
        |_| true,
        move |_| Ok(source.clone()),
        |error| (StatusCode::FORBIDDEN, format!("CSRF: {:?}", error.kind())).into_response(),
    );
    let cors_config = RuntimeCorsConfig::new(
        |_| {
            Ok(std::sync::Arc::new(RuntimeCorsPolicy {
                enabled: true,
                allowed_origins: CorsAllowedOrigins::List(vec!["http://localhost:5173".into()]),
                allow_credentials: true,
                max_age_secs: 600,
            }))
        },
        |_| false,
        |error| {
            let status = match error.kind() {
                CorsMiddlewareErrorKind::InvalidRequest => StatusCode::BAD_REQUEST,
                CorsMiddlewareErrorKind::InvalidResponse => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (status, format!("CORS: {:?}", error.kind())).into_response()
        },
    )
    .rejection_response(|_| {
        (
            StatusCode::FORBIDDEN,
            axum::Json(serde_json::json!({"code": "example.cors_denied"})),
        )
            .into_response()
    })
    .allowed_methods(["GET", "POST", "OPTIONS"])
    .allowed_headers(["content-type", "x-example-csrf"])
    .exposed_headers(["x-request-id"])
    .request_origin(|_| Ok(Some("http://127.0.0.1:3000".into())));
    // The process's one time source, built once: the same `Arc` goes to
    // `aster_forge_db::clock::Clock::new` and to every type that reads time (#443).
    let source: std::sync::Arc<dyn aster_forge_utils::time::TimeSource> =
        std::sync::Arc::new(aster_forge_utils::time::SystemClock);
    // The product's cache and its one GCRA limiter, built once at startup. A memory cache keeps
    // each tier in process; a Redis cache makes every tier one limit across the deployment.
    let cache = create_cache(
        &CacheConfig::default(),
        CacheBackendFailurePolicy::ReturnError,
        CacheMetrics::disabled(),
    )
    .await?;
    let limiter = GcraLimiter::new(cache, RedisEvictionPolicy::RequireNoEviction, source).await?;
    let ip_config = ip_limit(&limiter)?;
    let router = Router::new()
        .route(
            "/api/demo",
            get(|| async { "ok" }).post(|| async { "updated" }),
        )
        .route_layer(middleware::from_fn_with_state(csrf_config, csrf))
        .route("/health", get(|| async { "healthy" }))
        .layer(middleware::from_fn_with_state(ip_config, ip_rate_limit))
        .layer(middleware::from_fn_with_state(cors_config, runtime_cors))
        .layer(middleware::from_fn(security_headers))
        .layer(middleware::from_fn(request_id))
        .layer(middleware::from_fn_with_state(
            ClientAddressConfig::new(TrustedProxies::default(), Scheme::Http),
            client_address,
        ));
    #[cfg(feature = "metrics")]
    let router = router
        .layer(middleware::from_fn(
            aster_forge_middleware::metrics::axum::metrics,
        ))
        .layer(axum::Extension(aster_forge_metrics::NoopMetrics::arc()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:3000").await?;
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

/// The API's IP limit on the product's GCRA `limiter`.
fn ip_limit(limiter: &GcraLimiter) -> Result<IpRateLimitConfig, Box<dyn std::error::Error>> {
    Ok(IpRateLimitConfig::new(
        aster_forge_middleware::rate_limit::RateLimitEnforcement::Enforced,
        limiter,
        RateLimitTier::new(
            ReverseDns::new("com.example.service.rate-limit.api"),
            // A product deserializes this from its `[rate_limit]` tiers.
            GcraLimitConfig::new(
                NonZeroU64::new(1).ok_or("invalid quota period")?,
                NonZeroU32::new(20).ok_or("invalid burst")?,
            )?,
            // Abuse protection: degrade to this instance's bucket while Redis is unavailable.
            GcraFallback::Local,
            RateLimitMetrics::disabled(),
        ),
        |rejection| {
            let wait = rejection.retry_after_seconds();
            let mut response = StatusCode::TOO_MANY_REQUESTS.into_response();
            if let Ok(value) = HeaderValue::from_str(&wait.to_string()) {
                response.headers_mut().insert("retry-after", value);
            }
            response
        },
    ))
}
