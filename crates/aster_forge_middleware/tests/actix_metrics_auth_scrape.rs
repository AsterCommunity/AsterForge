//! Product-shaped wiring: `MetricsBasicAuth` wrapping the real Prometheus scrape resource.

use actix_web::http::{StatusCode, header};
use actix_web::{App, test, web};
use aster_forge_crypto::{
    PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor, hash_password,
};
use aster_forge_metrics::{
    MetricDescriptor, MetricsBasicAuthConfig, MetricsProvider, ObservabilityConfig, ProductCounter,
};
use aster_forge_middleware::basic_auth::actix::BasicRealm;
use aster_forge_middleware::metrics_auth::actix::{MetricsBasicAuth, MetricsBasicAuthMiddleware};
use aster_forge_observability::actix::prometheus_resource;
use base64::{Engine, prelude::BASE64_STANDARD};

const REALM: BasicRealm = BasicRealm::new("Forge metrics");

fn scrape_config() -> MetricsBasicAuthConfig {
    let policy = PasswordHashPolicy::new(
        PasswordHashWorkFactor::new(8, 1, 1, 32).unwrap(),
        PasswordHashVerificationLimits::default(),
    )
    .unwrap();
    MetricsBasicAuthConfig {
        enabled: true,
        username: "prometheus".into(),
        password_hash: hash_password("scrape-secret", &policy).unwrap(),
    }
}

fn provider() -> MetricsProvider {
    let provider = MetricsProvider::builder()
        .with_prometheus()
        .unwrap()
        .build()
        .unwrap();
    let handle = provider
        .register_batch(&[
            MetricDescriptor::counter("forge", "scrapes", "Scrapes.", &[]).with_unit("{scrape}"),
        ])
        .unwrap()
        .remove(0);
    ProductCounter::from_handle(handle)
        .unwrap()
        .bind(&[])
        .inc(3);
    provider
}

fn authorization() -> String {
    format!(
        "Basic {}",
        BASE64_STANDARD.encode("prometheus:scrape-secret")
    )
}

#[actix_web::test]
async fn product_config_validates_and_gates_the_real_scrape_resource() {
    let mut observability = ObservabilityConfig::default();
    observability.prometheus.enabled = true;
    observability.prometheus.basic_auth = Some(scrape_config());
    aster_forge_config::ValidatableConfig::validate(&observability).unwrap();

    let scrape_auth = web::Data::new(MetricsBasicAuth::new(
        observability
            .prometheus
            .basic_auth
            .clone()
            .unwrap_or_default(),
        REALM,
    ));
    let provider = provider();
    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(provider.clone()))
            .app_data(scrape_auth)
            .service(
                web::scope("/health")
                    .route("", web::get().to(|| async { "ok" }))
                    .service(prometheus_resource("/metrics").wrap(MetricsBasicAuthMiddleware)),
            ),
    )
    .await;

    let denied = test::call_service(
        &app,
        test::TestRequest::get().uri("/health/metrics").to_request(),
    )
    .await;
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        denied.headers().get(header::WWW_AUTHENTICATE).unwrap(),
        "Basic realm=\"Forge metrics\", charset=\"UTF-8\""
    );
    assert_eq!(
        denied.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );
    assert!(denied.headers().get(header::CONTENT_TYPE).is_none());
    assert!(test::read_body(denied).await.is_empty());

    let scraped = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/health/metrics")
            .insert_header((header::AUTHORIZATION, authorization()))
            .to_request(),
    )
    .await;
    assert_eq!(scraped.status(), StatusCode::OK);
    assert_eq!(
        scraped.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/plain; version=0.0.4; charset=utf-8"
    );
    assert_eq!(
        scraped.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );
    let body = String::from_utf8(test::read_body(scraped).await.to_vec()).unwrap();
    assert!(body.contains("forge_scrapes_total 3"), "{body}");

    // Only the scrape resource is gated.
    let health =
        test::call_service(&app, test::TestRequest::get().uri("/health").to_request()).await;
    assert_eq!(health.status(), StatusCode::OK);

    // An authenticated scrape of an unavailable provider keeps the observability 503 and no-store.
    provider
        .shutdown(std::time::Duration::from_secs(1))
        .await
        .unwrap();
    let unavailable = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/health/metrics")
            .insert_header((header::AUTHORIZATION, authorization()))
            .to_request(),
    )
    .await;
    assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        unavailable.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );
}

#[actix_web::test]
async fn unconfigured_auth_leaves_the_real_scrape_resource_open() {
    let provider = provider();
    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(provider.clone()))
            .app_data(web::Data::new(MetricsBasicAuth::new(
                MetricsBasicAuthConfig::default(),
                REALM,
            )))
            .service(prometheus_resource("/metrics").wrap(MetricsBasicAuthMiddleware)),
    )
    .await;
    let response =
        test::call_service(&app, test::TestRequest::get().uri("/metrics").to_request()).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/plain; version=0.0.4; charset=utf-8"
    );
    assert_eq!(
        response.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );
    assert!(
        String::from_utf8(test::read_body(response).await.to_vec())
            .unwrap()
            .contains("forge_scrapes_total 3")
    );
}
