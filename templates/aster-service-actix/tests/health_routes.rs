//! HTTP health route integration tests.

#[macro_use]
mod common;

use actix_web::{http::StatusCode, test};

#[cfg(all(debug_assertions, feature = "openapi"))]
#[actix_web::test]
async fn openapi_and_swagger_routes_serve_documentation() {
    let (state, _database) = common::setup().await;
    let app = create_test_app!(state);

    let response = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api-docs/openapi.json")
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let doc: serde_json::Value = test::read_body_json(response).await;
    assert_eq!(doc["openapi"], "3.1.0");
    assert!(doc["paths"]["/health"]["get"]["responses"]["200"].is_object());
    assert!(doc["paths"]["/health/ready"]["get"]["responses"]["503"].is_object());

    let response = test::call_service(
        &app,
        test::TestRequest::get().uri("/swagger-ui/").to_request(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = test::read_body(response).await;
    let html = std::str::from_utf8(&body).expect("Swagger UI HTML should be UTF-8");
    assert!(html.contains("swagger-ui-bundle.js"));

    let response = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/swagger-ui/swagger-initializer.js")
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = test::read_body(response).await;
    let script = std::str::from_utf8(&body).expect("Swagger UI initializer should be UTF-8");
    assert!(script.contains("/api-docs/openapi.json"));
}

#[actix_web::test]
async fn health_and_ready_routes_return_ok() {
    let (state, _database) = common::setup().await;
    let app = create_test_app!(state);

    let health =
        test::call_service(&app, test::TestRequest::get().uri("/health").to_request()).await;
    assert_eq!(health.status(), StatusCode::OK);
    let health_body: serde_json::Value = test::read_body_json(health).await;
    assert_eq!(health_body["status"], "ok");
    assert!(health_body.get("runtime_id").is_none());
    assert!(health_body.get("cache_backend").is_none());
    assert!(health_body.get("config_sync_enabled").is_none());
    assert!(health_body.get("components").is_none());

    let ready = test::call_service(
        &app,
        test::TestRequest::get().uri("/health/ready").to_request(),
    )
    .await;
    assert_eq!(ready.status(), StatusCode::OK);
    let ready_body: serde_json::Value = test::read_body_json(ready).await;
    assert_eq!(ready_body["status"], "ready");
    assert!(ready_body.get("runtime_id").is_none());
    assert!(ready_body.get("cache_backend").is_none());
    assert!(ready_body.get("config_sync_enabled").is_none());
    assert!(ready_body.get("components").is_none());
}

#[actix_web::test]
async fn dropped_log_lines_degrade_readiness() {
    let (state, _database) = common::setup_with_logging_health(aster_forge_logging::SinkHealth {
        dropped_lines: 1,
        write_errors: 0,
    })
    .await;
    let app = create_test_app!(state);

    let ready = test::call_service(
        &app,
        test::TestRequest::get().uri("/health/ready").to_request(),
    )
    .await;
    assert_eq!(ready.status(), StatusCode::SERVICE_UNAVAILABLE);
    let ready_body: serde_json::Value = test::read_body_json(ready).await;
    assert_eq!(ready_body["status"], "not_ready");
}

#[actix_web::test]
async fn health_head_routes_return_probe_status_without_body() {
    let (state, _database) = common::setup().await;
    let app = create_test_app!(state);

    for path in ["/health", "/health/ready"] {
        let response = test::call_service(
            &app,
            test::TestRequest::default()
                .method(actix_web::http::Method::HEAD)
                .uri(path)
                .to_request(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().contains_key("x-request-id"));
        assert!(response.headers().contains_key("x-content-type-options"));
    }
}

#[actix_web::test]
async fn api_scope_returns_json_404_instead_of_frontend_fallback() {
    let (state, _database) = common::setup().await;
    let app = create_test_app!(state);

    let response = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/v1/missing-route")
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );

    let body: serde_json::Value = test::read_body_json(response).await;
    assert_eq!(body["code"], "endpoint_not_found");
    assert_eq!(body["msg"], "endpoint not found");
    assert_eq!(body["error"]["retryable"], false);
    assert!(body.get("data").is_none());
    assert!(body["error"].get("diagnostic").is_none());
}

#[actix_web::test]
async fn api_scope_root_returns_json_404_instead_of_frontend_fallback() {
    let (state, _database) = common::setup().await;
    let app = create_test_app!(state);

    let response =
        test::call_service(&app, test::TestRequest::get().uri("/api/v1").to_request()).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body: serde_json::Value = test::read_body_json(response).await;
    assert_eq!(body["code"], "endpoint_not_found");
}

#[actix_web::test]
async fn frontend_fallback_still_serves_spa_routes() {
    let (state, _database) = common::setup().await;
    let app = create_test_app!(state);

    let response = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/settings/runtime")
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/html"))
    );
}

#[actix_web::test]
async fn frontend_index_sets_csp_header_and_meta_without_header_only_directives() {
    use {{crate_name}} as service;
    use service::api::routes::frontend::{FRONTEND_CSP_HEADER, FRONTEND_CSP_META};

    let (state, _database) = common::setup().await;
    let app = create_test_app!(state);

    let response = test::call_service(&app, test::TestRequest::get().uri("/").to_request()).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("content-security-policy")
            .and_then(|value| value.to_str().ok()),
        Some(FRONTEND_CSP_HEADER)
    );
    assert!(
        response
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("no-cache"))
    );

    let body = test::read_body(response).await;
    let html = std::str::from_utf8(&body).expect("index html should be utf-8");
    let escaped_csp = FRONTEND_CSP_META.replace('\'', "&#39;");
    assert!(
        html.contains(&format!(
            "<meta http-equiv=\"Content-Security-Policy\" content=\"{escaped_csp}\" />"
        )),
        "expected index.html to include CSP meta tag"
    );
    assert!(
        !html.contains("frame-ancestors"),
        "meta CSP should not include header-only frame-ancestors directive"
    );
    assert!(html.contains(env!("CARGO_PKG_VERSION")));
}

#[actix_web::test]
async fn frontend_csp_constants_split_header_only_directives() {
    use {{crate_name}} as service;
    use service::api::routes::frontend::{FRONTEND_CSP_HEADER, FRONTEND_CSP_META};

    assert!(
        FRONTEND_CSP_HEADER.contains("frame-ancestors 'self'"),
        "header CSP should retain frame-ancestors"
    );
    assert!(
        !FRONTEND_CSP_META.contains("frame-ancestors"),
        "meta CSP should exclude frame-ancestors"
    );
    assert!(
        FRONTEND_CSP_META.contains("connect-src 'self' http: https: ws: wss:"),
        "meta CSP should still allow browser connections"
    );
}

#[actix_web::test]
async fn frontend_assets_use_expected_content_types_and_cache_headers() {
    let (state, _database) = common::setup().await;
    let app = create_test_app!(state);

    let favicon = test::call_service(
        &app,
        test::TestRequest::get().uri("/favicon.svg").to_request(),
    )
    .await;
    assert_eq!(favicon.status(), StatusCode::OK);
    assert_eq!(
        favicon
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("image/svg+xml")
    );
    assert_eq!(
        favicon
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("public, max-age=86400")
    );

    let missing_pwa_file = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/manifest.webmanifest")
            .to_request(),
    )
    .await;
    assert_eq!(missing_pwa_file.status(), StatusCode::NOT_FOUND);
    let body = test::read_body(missing_pwa_file).await;
    assert_eq!(&body[..], b"File not found");
}

#[actix_web::test]
async fn frontend_asset_traversal_is_rejected() {
    let (state, _database) = common::setup().await;
    let app = create_test_app!(state);

    let response = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/assets/../index.html")
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[actix_web::test]
async fn base_http_middleware_adds_request_id_and_security_headers() {
    let (state, _database) = common::setup().await;
    let app = create_test_app!(state);

    let response =
        test::call_service(&app, test::TestRequest::get().uri("/health").to_request()).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().contains_key("x-request-id"));
    assert_eq!(
        response
            .headers()
            .get("x-frame-options")
            .and_then(|value| value.to_str().ok()),
        Some("SAMEORIGIN")
    );
    assert_eq!(
        response
            .headers()
            .get("referrer-policy")
            .and_then(|value| value.to_str().ok()),
        Some("strict-origin-when-cross-origin")
    );
    assert_eq!(
        response
            .headers()
            .get("x-content-type-options")
            .and_then(|value| value.to_str().ok()),
        Some("nosniff")
    );
}

#[cfg(feature = "metrics")]
#[actix_web::test]
async fn metrics_route_exports_prometheus_text() {
    let mut config = {{crate_name}}::config::AppConfig::default();
    config.observability.prometheus.enabled = true;
    let (state, _database) = common::setup_with_config(config).await;
    state
        .metrics
        .record_config_reload("test", "reloaded", "ok", 1, 0.001);
    state.metrics.set_background_tasks_pending(1);
    let app = create_test_app!(state);

    let ready = test::call_service(
        &app,
        test::TestRequest::get().uri("/health/ready").to_request(),
    )
    .await;
    assert_eq!(ready.status(), StatusCode::OK);

    let response = test::call_service(
        &app,
        test::TestRequest::get().uri("/health/metrics").to_request(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = test::read_body(response).await;
    let body = std::str::from_utf8(&body).expect("metrics body should be utf-8");
    assert!(body.contains("db_client_operation_duration_seconds_count"));
    assert!(body.contains("aster_runtime_health_status"));
    assert!(body.contains("aster_runtime_component_health_status"));
    assert!(body.contains("aster_task_pending"));
    assert!(body.contains("aster_config_reloads_total"));
}

#[cfg(feature = "metrics")]
#[actix_web::test]
async fn metrics_route_requires_the_configured_scrape_credential() {
    use actix_web::http::header;
    use aster_forge_config::ValidatableConfig;
    use aster_forge_crypto::{
        PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor, hash_password,
    };

    let policy = PasswordHashPolicy::new(
        PasswordHashWorkFactor::new(8, 1, 1, 32).expect("test work factor should be valid"),
        PasswordHashVerificationLimits::default(),
    )
    .expect("test policy should be valid");
    let mut config = {{crate_name}}::config::AppConfig::default();
    config.observability.prometheus.enabled = true;
    config.observability.prometheus.basic_auth =
        Some(aster_forge_metrics::MetricsBasicAuthConfig {
            enabled: true,
            username: "prometheus".to_string(),
            password_hash: hash_password("scrape-secret", &policy).expect("test hash should build"),
        });
    config
        .observability
        .validate()
        .expect("scrape credential config should validate");
    let (state, _database) = common::setup_with_config(config).await;
    let app = create_test_app!(state);

    let denied = test::call_service(
        &app,
        test::TestRequest::get().uri("/health/metrics").to_request(),
    )
    .await;
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        denied
            .headers()
            .get(header::WWW_AUTHENTICATE)
            .and_then(|value| value.to_str().ok()),
        Some(concat!(
            "Basic realm=\"",
            env!("CARGO_PKG_NAME"),
            " metrics\", charset=\"UTF-8\""
        ))
    );
    assert!(test::read_body(denied).await.is_empty());

    // base64("prometheus:scrape-secret")
    let scraped = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/health/metrics")
            .insert_header((
                header::AUTHORIZATION,
                "Basic cHJvbWV0aGV1czpzY3JhcGUtc2VjcmV0",
            ))
            .to_request(),
    )
    .await;
    assert_eq!(scraped.status(), StatusCode::OK);
    assert_eq!(
        scraped
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );

    // Health probes stay unauthenticated.
    let health =
        test::call_service(&app, test::TestRequest::get().uri("/health").to_request()).await;
    assert_eq!(health.status(), StatusCode::OK);
}

#[cfg(feature = "metrics")]
#[actix_web::test]
async fn metrics_route_is_absent_unless_prometheus_is_enabled() {
    let config: {{crate_name}}::config::AppConfig =
        toml::from_str("[observability]\n").expect("empty observability table should parse");
    assert!(!config.observability.prometheus.enabled);
    assert!(
        !{{crate_name}}::config::AppConfig::default()
            .observability
            .prometheus
            .enabled
    );
    let (state, _database) = common::setup_with_config(config).await;
    let app = create_test_app!(state);
    let response = test::call_service(
        &app,
        test::TestRequest::get().uri("/health/metrics").to_request(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}
