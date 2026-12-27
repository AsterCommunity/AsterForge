//! Actix composition based on `AsterDrive`'s app-data, policy resolver and response adapters.
use actix_web::{App, Error, HttpResponse, HttpServer, web};
use aster_forge_cache::GcraLimitConfig;
use aster_forge_cache::{
    CacheBackendFailurePolicy, CacheConfig, CacheMetrics, GcraFallback, GcraLimiter,
    RedisEvictionPolicy, create_cache,
};
use aster_forge_middleware::client_ip::actix::ClientAddressMiddleware;
use aster_forge_middleware::cors::actix::{RuntimeCors, RuntimeCorsConfig};
use aster_forge_middleware::cors::{
    CorsCredentials, CorsGrant, CorsMiddlewareError, CorsMiddlewareErrorKind, RuntimeCorsPolicy,
};
use aster_forge_middleware::rate_limit::actix::{RateLimit, build_ip_rate_limit_config};
use aster_forge_middleware::rate_limit::{RateLimitMetrics, RateLimitTier};
use aster_forge_middleware::request_id::actix::RequestIdMiddleware;
use aster_forge_middleware::security_headers::actix::default_headers;
use aster_forge_utils::{net::TrustedProxies, reverse_dns::ReverseDns};
use std::{
    io,
    num::{NonZeroU32, NonZeroU64},
    sync::{Arc, RwLock},
};

// A cookie-authenticated product checks CSRF with `aster_forge_auth::browser::BrowserSessions`
// (#734): the session transport owns its cookies, the source check and the double-submit token.
struct AppState {
    cors: RwLock<Arc<RuntimeCorsPolicy>>,
}

fn cors_error(error: &CorsMiddlewareError) -> Error {
    match error.kind() {
        CorsMiddlewareErrorKind::InvalidRequest => {
            actix_web::error::ErrorBadRequest(error.to_string())
        }
        CorsMiddlewareErrorKind::InvalidResponse | CorsMiddlewareErrorKind::InvalidPolicy => {
            actix_web::error::ErrorInternalServerError(error.to_string())
        }
    }
}

fn runtime_cors() -> RuntimeCors {
    RuntimeCors::new(
        RuntimeCorsConfig::new(
            |req| {
                let state = req.app_data::<web::Data<AppState>>().ok_or_else(|| {
                    actix_web::error::ErrorInternalServerError("missing example state")
                })?;
                #[expect(
                    clippy::map_err_ignore,
                    reason = "a poisoned lock's error holds the guard, which cannot become a source"
                )]
                let policy = state.cors.read().map_err(|_| {
                    actix_web::error::ErrorInternalServerError("policy unavailable")
                })?;
                Ok(Arc::clone(&policy))
            },
            |path| path == "/health",
            |error| cors_error(&error),
        )
        .rejection_response(|_| {
            HttpResponse::Forbidden().json(serde_json::json!({"code": "example.cors_denied"}))
        })
        .allowed_methods(["GET", "POST", "OPTIONS"])
        .allowed_headers(["content-type", "x-csrf-token"])
        .exposed_headers(["x-request-id"]),
    )
}

#[actix_web::main]
async fn main() -> io::Result<()> {
    let state = web::Data::new(AppState {
        cors: RwLock::new(Arc::new(RuntimeCorsPolicy {
            grant: CorsGrant::List {
                origins: vec!["http://localhost:5173".into()],
                credentials: CorsCredentials::Allowed,
            },
            max_age_secs: 600,
            // The product's public origins setting: its own pages pass without a policy match.
            public_origins: aster_forge_utils::url::PublicSiteOrigins::default(),
        })),
    });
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
    .await
    .map_err(io::Error::other)?;
    let limiter = GcraLimiter::new(cache, RedisEvictionPolicy::RequireNoEviction, source)
        .await
        .map_err(io::Error::other)?;
    let api_limit = build_ip_rate_limit_config(
        &limiter,
        RateLimitTier::new(
            ReverseDns::new("com.example.service.rate-limit.api"),
            // A product deserializes this from its `[rate_limit]` tiers.
            GcraLimitConfig::new(
                NonZeroU64::new(1).ok_or_else(|| io::Error::other("invalid period"))?,
                NonZeroU32::new(20).ok_or_else(|| io::Error::other("invalid burst"))?,
            )
            .map_err(io::Error::other)?,
            // Abuse protection: degrade to this instance's bucket while Redis is unavailable.
            GcraFallback::Local,
            RateLimitMetrics::disabled(),
        ),
        |rejection, mut response| {
            // The builder already carries `Retry-After`.
            response.json(serde_json::json!({
                "code": "example_limit",
                "retry_after": rejection.retry_after_seconds(),
            }))
        },
        |mut response| {
            // The builder already carries the `500 Internal Server Error` status.
            response.json(serde_json::json!({ "code": "internal_error" }))
        },
    );
    HttpServer::new(move || {
        let app = App::new()
            .app_data(state.clone())
            .service(
                web::scope("/api")
                    .route(
                        "/demo",
                        web::get().to(|| async { HttpResponse::Ok().body("ok") }),
                    )
                    .route(
                        "/demo",
                        web::post().to(|| async { HttpResponse::Ok().body("updated") }),
                    ),
            )
            .route(
                "/health",
                web::get().to(|| async { HttpResponse::Ok().body("healthy") }),
            )
            .wrap(RateLimit::new(&api_limit))
            .wrap(runtime_cors())
            .wrap(default_headers())
            .wrap(RequestIdMiddleware)
            // Outermost: everything inside reads the request's `ClientAddress`. A product
            // deserializes the trusted proxies from its configuration; an invalid entry refuses
            // startup.
            .wrap(ClientAddressMiddleware::new(TrustedProxies::default()));
        #[cfg(feature = "metrics")]
        let app = app
            .app_data(web::Data::<dyn aster_forge_metrics::MetricsRecorder>::from(
                aster_forge_metrics::NoopMetrics::arc(),
            ))
            .wrap(aster_forge_middleware::metrics::actix::MetricsMiddleware);
        // Only ClientAddressMiddleware reads the request authority and forwarding headers.
        // CORS uses the configured public origins, not the request's own origin.
        app
    })
    .bind(("127.0.0.1", 3000))?
    .run()
    .await
}
