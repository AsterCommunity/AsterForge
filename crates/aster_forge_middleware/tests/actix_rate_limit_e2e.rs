//! Real HTTP tests for Actix middleware composition around rate-limit responses.
#![cfg_attr(
    feature = "actix",
    expect(
        clippy::let_underscore_must_use,
        reason = "test code: a panic fails the test"
    )
)]
#![cfg(feature = "actix")]

use actix_web::{App, HttpResponse, HttpServer, web};
use aster_forge_middleware::client_ip::actix::ClientAddressMiddleware;
use aster_forge_middleware::cors::actix::{RuntimeCors, RuntimeCorsConfig};
use aster_forge_middleware::cors::{CorsCredentials, CorsGrant, RuntimeCorsPolicy};
use aster_forge_middleware::rate_limit::actix::{
    ClientAddressKeyExtractor, RateLimit, RateLimiterConfig,
};
use aster_forge_middleware::request_id::actix::RequestIdMiddleware;
use aster_forge_middleware::security_headers::actix::default_headers;
use aster_forge_utils::net::TrustedProxies;
use governor::clock::FakeRelativeClock;
use std::num::{NonZeroU32, NonZeroU64};

/// A GCRA limiter on a memory cache: the in-process mode, as a single-instance product runs.
async fn memory_limiter() -> aster_forge_cache::GcraLimiter {
    let cache: std::sync::Arc<dyn aster_forge_cache::CacheBackend> = std::sync::Arc::new(
        aster_forge_cache::MemoryCache::new(60, aster_forge_cache::CacheMetrics::disabled()),
    );
    aster_forge_cache::GcraLimiter::new(
        cache,
        aster_forge_cache::RedisEvictionPolicy::default(),
        std::sync::Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await
    .unwrap()
}

fn tier() -> aster_forge_middleware::rate_limit::RateLimitTier {
    aster_forge_middleware::rate_limit::RateLimitTier::new(
        aster_forge_utils::reverse_dns::ReverseDns::new("com.astercosm.forge.test.e2e"),
        aster_forge_cache::GcraLimitConfig::new(
            NonZeroU64::new(60).unwrap(),
            NonZeroU32::new(1).unwrap(),
        )
        .unwrap(),
        aster_forge_cache::GcraFallback::Local,
        aster_forge_middleware::rate_limit::RateLimitMetrics::disabled(),
    )
}

#[actix_web::test]
async fn rate_limit_rejection_keeps_outer_http_middleware_headers() {
    initialize_tls();

    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();

    let clock = FakeRelativeClock::default();
    let limit = RateLimiterConfig::with_clock(
        &memory_limiter().await,
        tier(),
        ClientAddressKeyExtractor::new(
            move |rejection, mut response| {
                let retry_after = rejection.retry_after_seconds();
                response.body(format!("retry in {retry_after}s"))
            },
            |mut response| response.finish(),
        ),
        clock,
    );
    let server = HttpServer::new(move || {
        let cors = RuntimeCorsConfig::new(
            |_| {
                Ok(std::sync::Arc::new(RuntimeCorsPolicy {
                    grant: CorsGrant::List {
                        origins: vec!["https://client.example".to_owned()],
                        credentials: CorsCredentials::Refused,
                    },
                    max_age_secs: 60,
                    public_origins: aster_forge_utils::url::PublicSiteOrigins::default(),
                }))
            },
            |_| false,
            |error| actix_web::error::ErrorInternalServerError(error.to_string()),
        )
        .exposed_headers(["Retry-After", "X-Request-ID"]);
        App::new()
            .wrap(RateLimit::new(&limit))
            .wrap(RuntimeCors::new(cors))
            .wrap(default_headers())
            .wrap(RequestIdMiddleware)
            .wrap(ClientAddressMiddleware::new(TrustedProxies::default()))
            .route(
                "/limited",
                web::get().to(|| async { HttpResponse::Ok().body("ok") }),
            )
    })
    .workers(1)
    .listen(listener)
    .unwrap()
    .run();
    let server_handle = server.handle();
    let server_task = actix_web::rt::spawn(server);

    let client = aster_forge_http::HttpClient::builder()
        .no_proxy()
        .build()
        .unwrap();
    let url = format!("http://{address}/limited");
    let first = client
        .get(&url)
        .header("Origin", "https://client.example")
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), http::StatusCode::OK);
    assert!(first.headers().contains_key("x-request-id"));
    assert!(first.headers().contains_key("access-control-allow-origin"));

    let rejected = client
        .get(&url)
        .header("Origin", "https://client.example")
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), http::StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        rejected.headers()["access-control-allow-origin"],
        "https://client.example"
    );
    assert!(rejected.headers().contains_key("x-request-id"));
    assert_eq!(
        rejected.headers()["access-control-expose-headers"],
        "Retry-After, X-Request-ID"
    );
    assert_eq!(rejected.headers()["x-content-type-options"], "nosniff");
    let retry_after = rejected.headers()["retry-after"].to_str().unwrap();
    let retry_after_seconds = retry_after.parse::<u64>().unwrap();
    assert!(retry_after_seconds > 0);
    assert!(
        rejected
            .text()
            .await
            .unwrap()
            .contains(&format!("retry in {retry_after_seconds}s"))
    );

    server_handle.stop(true).await;
    server_task.await.unwrap().unwrap();
}

#[actix_web::test]
async fn rate_limit_wraps_body_transforming_cors_middleware() {
    let limit = RateLimiterConfig::new(
        &memory_limiter().await,
        tier(),
        ClientAddressKeyExtractor::new(
            |_rejection, mut response| response.finish(),
            |mut response| response.finish(),
        ),
    );
    let cors = RuntimeCorsConfig::new(
        |_| {
            Ok(std::sync::Arc::new(RuntimeCorsPolicy {
                grant: CorsGrant::List {
                    origins: vec!["https://client.example".to_owned()],
                    credentials: CorsCredentials::Refused,
                },
                max_age_secs: 60,
                public_origins: aster_forge_utils::url::PublicSiteOrigins::default(),
            }))
        },
        |_| false,
        |error| actix_web::error::ErrorInternalServerError(error.to_string()),
    );
    let app = actix_web::test::init_service(
        App::new()
            .wrap(RuntimeCors::new(cors))
            .wrap(aster_forge_middleware::rate_limit::actix::RateLimit::new(
                &limit,
            ))
            .wrap(ClientAddressMiddleware::new(TrustedProxies::default()))
            .route("/", web::get().to(|| async { HttpResponse::Ok().finish() })),
    )
    .await;

    let response = actix_web::test::call_service(
        &app,
        actix_web::test::TestRequest::get()
            .uri("/")
            .insert_header(("host", "api.example"))
            .peer_addr("127.0.0.1:1".parse().unwrap())
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), actix_web::http::StatusCode::OK);
}

fn initialize_tls() {
    let provider = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider();
    let _ = provider.install_default();
}
