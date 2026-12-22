use std::sync::{Arc, Mutex};

use actix_web::{
    App, HttpResponse,
    http::{
        StatusCode,
        header::{self, HeaderValue},
    },
    test, web,
};

use super::{CorsMiddlewareErrorKind, RuntimeCors, RuntimeCorsConfig, RuntimeCorsPolicy};
use crate::cors::CorsAllowedOrigins;

fn test_config() -> RuntimeCorsConfig {
    RuntimeCorsConfig::new(
        |_req| {
            Ok(Arc::new(RuntimeCorsPolicy {
                enabled: true,
                allowed_origins: CorsAllowedOrigins::List(vec![
                    "https://panel.example.com".to_string(),
                ]),
                allow_credentials: true,
                max_age_secs: 600,
                public_origins: aster_forge_utils::url::PublicSiteOrigins::default(),
            }))
        },
        |path| path == "/",
        |error| actix_web::error::ErrorBadRequest(error.to_string()),
    )
    .allowed_methods(["GET", "POST", "OPTIONS"])
    .allowed_headers([
        "authorization",
        "content-type",
        "x-csrf-token",
        "x-request-id",
    ])
    .exposed_headers(["content-length", "x-request-id"])
}

#[actix_web::test]
async fn shared_header_adapter_preserves_multiple_vary_and_cookie_values() {
    let app = test::init_service(App::new().wrap(RuntimeCors::new(test_config())).route(
        "/api/demo",
        web::get().to(|| async {
            HttpResponse::Ok()
                .append_header((header::VARY, "Accept-Encoding, origin"))
                .append_header((header::VARY, "Accept-Language"))
                .append_header((header::SET_COOKIE, "a=1"))
                .append_header((header::SET_COOKIE, "b=2"))
                .finish()
        }),
    ))
    .await;
    let response = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/demo")
            .insert_header((header::ORIGIN, "https://panel.example.com"))
            .to_request(),
    )
    .await;
    let vary = response
        .headers()
        .get(header::VARY)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(vary.contains("Accept-Encoding"));
    assert!(vary.contains("Accept-Language"));
    assert_eq!(vary.to_ascii_lowercase().matches("origin").count(), 1);
    assert_eq!(
        response
            .headers()
            .get_all(header::SET_COOKIE)
            .map(|value| value.to_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["a=1", "b=2"]
    );
}

#[actix_web::test]
async fn cors_middleware_allows_configured_preflight() {
    let app = test::init_service(
        App::new()
            .wrap(RuntimeCors::new(test_config()))
            .route("/api/demo", web::post().to(HttpResponse::Ok)),
    )
    .await;

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::OPTIONS)
        .uri("/api/demo")
        .insert_header((header::ORIGIN, "https://panel.example.com"))
        .insert_header((header::ACCESS_CONTROL_REQUEST_METHOD, "POST"))
        .insert_header((
            header::ACCESS_CONTROL_REQUEST_HEADERS,
            "content-type, x-csrf-token",
        ))
        .to_request();
    let response = test::call_service(&app, req).await;

    assert_eq!(response.status(), 204);
    assert_eq!(
        response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
        Some(&HeaderValue::from_static("https://panel.example.com"))
    );
    assert_eq!(
        response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS),
        Some(&HeaderValue::from_static("true"))
    );
}

#[actix_web::test]
async fn cors_middleware_matches_configured_allowed_headers_case_insensitively() {
    let config = RuntimeCorsConfig::new(
        |_req| {
            Ok(Arc::new(RuntimeCorsPolicy {
                enabled: true,
                allowed_origins: CorsAllowedOrigins::List(vec![
                    "https://panel.example.com".to_string(),
                ]),
                allow_credentials: true,
                max_age_secs: 600,
                public_origins: aster_forge_utils::url::PublicSiteOrigins::default(),
            }))
        },
        |path| path == "/",
        |error| actix_web::error::ErrorBadRequest(error.to_string()),
    )
    .allowed_methods(["GET", "POST", "OPTIONS"])
    .allowed_headers(["Content-Type", "X-CSRF-Token"]);
    let app = test::init_service(
        App::new()
            .wrap(RuntimeCors::new(config))
            .route("/api/demo", web::post().to(HttpResponse::Ok)),
    )
    .await;

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::OPTIONS)
        .uri("/api/demo")
        .insert_header((header::ORIGIN, "https://panel.example.com"))
        .insert_header((header::ACCESS_CONTROL_REQUEST_METHOD, "POST"))
        .insert_header((
            header::ACCESS_CONTROL_REQUEST_HEADERS,
            "content-type, x-csrf-token",
        ))
        .to_request();
    let response = test::call_service(&app, req).await;

    assert_eq!(response.status(), 204);
}

#[actix_web::test]
async fn cors_middleware_rejects_disallowed_origin() {
    let app = test::init_service(
        App::new()
            .wrap(RuntimeCors::new(test_config()))
            .route("/api/demo", web::post().to(HttpResponse::Ok)),
    )
    .await;

    let req = test::TestRequest::post()
        .uri("/api/demo")
        .insert_header((header::ORIGIN, "https://evil.example.com"))
        .to_request();
    let response = test::call_service(&app, req).await;

    assert_eq!(response.status(), 403);
    assert!(response.headers().contains_key(header::VARY));
}

#[actix_web::test]
async fn cors_middleware_does_not_parse_origins_when_policy_is_inactive() {
    let config = RuntimeCorsConfig::new(
        |_req| {
            Ok(Arc::new(RuntimeCorsPolicy {
                enabled: false,
                allowed_origins: CorsAllowedOrigins::None,
                allow_credentials: false,
                max_age_secs: 60,
                public_origins: aster_forge_utils::url::PublicSiteOrigins::default(),
            }))
        },
        |_| false,
        |error| actix_web::error::ErrorBadRequest(error.to_string()),
    );
    let app = test::init_service(
        App::new()
            .wrap(RuntimeCors::new(config))
            .route("/api/demo", web::get().to(HttpResponse::Ok)),
    )
    .await;

    let req = test::TestRequest::get()
        .uri("/api/demo")
        .insert_header((
            header::ORIGIN,
            "chrome-extension://iikmkjmpaadaobahmlepeloendndfphd",
        ))
        .to_request();
    let response = test::call_service(&app, req).await;

    assert_eq!(response.status(), 200);
    assert!(
        response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none()
    );
}

#[actix_web::test]
async fn cors_middleware_adds_vary_origin_to_public_origin_pass() {
    let config = RuntimeCorsConfig::new(
        |_req| {
            Ok(Arc::new(RuntimeCorsPolicy {
                enabled: true,
                allowed_origins: CorsAllowedOrigins::List(vec![
                    "https://panel.example.com".to_string(),
                ]),
                allow_credentials: true,
                max_age_secs: 60,
                public_origins: r#"["http://api.example.com"]"#.parse().expect("origins"),
            }))
        },
        |_| false,
        |error| actix_web::error::ErrorBadRequest(error.to_string()),
    );
    let app = test::init_service(
        App::new()
            .wrap(RuntimeCors::new(config))
            .route("/api/demo", web::get().to(HttpResponse::Ok)),
    )
    .await;
    let response = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/demo")
            .insert_header((header::ORIGIN, "http://api.example.com"))
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), 200);
    assert!(
        response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none()
    );
    let vary = response
        .headers()
        .get(header::VARY)
        .expect("a Pass response carries Vary")
        .to_str()
        .expect("ASCII Vary");
    assert!(vary.to_ascii_lowercase().contains("origin"), "{vary}");
}

#[actix_web::test]
async fn cors_middleware_accepts_configured_additional_origin_scheme() {
    const EXTENSION_ORIGIN: &str = "chrome-extension://iikmkjmpaadaobahmlepeloendndfphd";

    let config = RuntimeCorsConfig::new(
        |_req| {
            Ok(Arc::new(RuntimeCorsPolicy {
                enabled: true,
                allowed_origins: CorsAllowedOrigins::List(vec![EXTENSION_ORIGIN.to_string()]),
                allow_credentials: true,
                max_age_secs: 60,
                public_origins: aster_forge_utils::url::PublicSiteOrigins::default(),
            }))
        },
        |_| false,
        |error| actix_web::error::ErrorBadRequest(error.to_string()),
    )
    .additional_origin_schemes(["chrome-extension"])
    .allowed_methods(["GET", "OPTIONS"])
    .allowed_headers(["authorization"]);
    let app = test::init_service(
        App::new()
            .wrap(RuntimeCors::new(config))
            .route("/api/demo", web::get().to(HttpResponse::Ok)),
    )
    .await;

    let req = test::TestRequest::default()
        .method(actix_web::http::Method::OPTIONS)
        .uri("/api/demo")
        .insert_header((header::ORIGIN, EXTENSION_ORIGIN))
        .insert_header((header::ACCESS_CONTROL_REQUEST_METHOD, "GET"))
        .insert_header((header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization"))
        .to_request();
    let response = test::call_service(&app, req).await;

    assert_eq!(response.status(), 204);
    assert_eq!(
        response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
        Some(&HeaderValue::from_static(EXTENSION_ORIGIN))
    );
}

#[actix_web::test]
async fn cors_middleware_uses_runtime_policy_resolver() {
    let origins = Arc::new(Mutex::new(vec!["https://one.example.com".to_string()]));
    let config = RuntimeCorsConfig::new(
        {
            let origins = Arc::clone(&origins);
            move |_req| {
                Ok(Arc::new(RuntimeCorsPolicy {
                    enabled: true,
                    allowed_origins: CorsAllowedOrigins::List(
                        origins.lock().expect("origins lock").clone(),
                    ),
                    allow_credentials: false,
                    max_age_secs: 60,
                    public_origins: aster_forge_utils::url::PublicSiteOrigins::default(),
                }))
            }
        },
        |_| false,
        |error| actix_web::error::ErrorBadRequest(error.to_string()),
    )
    .allowed_methods(["GET"])
    .allowed_headers(["authorization"])
    .exposed_headers(["x-request-id"]);

    let app = test::init_service(
        App::new()
            .wrap(RuntimeCors::new(config))
            .route("/api/demo", web::get().to(HttpResponse::Ok)),
    )
    .await;

    *origins.lock().expect("origins lock") = vec!["https://two.example.com".to_string()];
    let req = test::TestRequest::get()
        .uri("/api/demo")
        .insert_header((header::ORIGIN, "https://two.example.com"))
        .to_request();
    let response = test::call_service(&app, req).await;

    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
        Some(&HeaderValue::from_static("https://two.example.com"))
    );
}

#[actix_web::test]
async fn cors_middleware_classifies_invalid_request_headers() {
    let kinds = Arc::new(Mutex::new(Vec::new()));
    let config = RuntimeCorsConfig::new(
        |_req| {
            Ok(Arc::new(RuntimeCorsPolicy {
                enabled: true,
                allowed_origins: CorsAllowedOrigins::Any,
                allow_credentials: false,
                max_age_secs: 60,
                public_origins: aster_forge_utils::url::PublicSiteOrigins::default(),
            }))
        },
        |_| false,
        {
            let kinds = Arc::clone(&kinds);
            move |error| {
                kinds.lock().expect("kinds lock").push(error.kind());
                actix_web::error::ErrorBadRequest(error.to_string())
            }
        },
    );
    let app = test::init_service(
        App::new()
            .wrap(RuntimeCors::new(config))
            .route("/api/demo", web::get().to(HttpResponse::Ok)),
    )
    .await;

    let invalid_origin = HeaderValue::from_bytes(&[0xff]).expect("opaque header value");
    let req = test::TestRequest::get()
        .uri("/api/demo")
        .insert_header((header::ORIGIN, invalid_origin))
        .to_request();
    let error = test::try_call_service(&app, req)
        .await
        .expect_err("invalid request header should return a service error");

    assert_eq!(
        error.as_response_error().status_code(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        *kinds.lock().expect("kinds lock"),
        vec![CorsMiddlewareErrorKind::InvalidRequest]
    );
}

#[actix_web::test]
async fn cors_middleware_classifies_invalid_response_headers() {
    let kinds = Arc::new(Mutex::new(Vec::new()));
    let config = RuntimeCorsConfig::new(
        |_req| {
            Ok(Arc::new(RuntimeCorsPolicy {
                enabled: true,
                allowed_origins: CorsAllowedOrigins::Any,
                allow_credentials: false,
                max_age_secs: 60,
                public_origins: aster_forge_utils::url::PublicSiteOrigins::default(),
            }))
        },
        |_| false,
        {
            let kinds = Arc::clone(&kinds);
            move |error| {
                kinds.lock().expect("kinds lock").push(error.kind());
                actix_web::error::ErrorInternalServerError(error.to_string())
            }
        },
    );
    let app = test::init_service(App::new().wrap(RuntimeCors::new(config)).route(
        "/api/demo",
        web::get().to(|| async {
            HttpResponse::Ok()
                .insert_header((
                    header::VARY,
                    HeaderValue::from_bytes(&[0xff]).expect("opaque header value"),
                ))
                .finish()
        }),
    ))
    .await;

    let req = test::TestRequest::get()
        .uri("/api/demo")
        .insert_header((header::ORIGIN, "https://panel.example.com"))
        .to_request();
    let error = test::try_call_service(&app, req)
        .await
        .expect_err("invalid response header should return a service error");

    assert_eq!(
        error.as_response_error().status_code(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(
        *kinds.lock().expect("kinds lock"),
        vec![CorsMiddlewareErrorKind::InvalidResponse]
    );
}
