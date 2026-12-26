use super::{RuntimeCorsConfig, RuntimeCorsPolicy, runtime_cors};
use crate::cors::{CorsAllowedOrigins, CorsCredentials, CorsGrant, CorsMiddlewareErrorKind};
use axum::{
    Router,
    body::{Body, to_bytes},
    middleware,
    response::{IntoResponse, Response},
    routing::any,
};
use http::{HeaderValue, Request, StatusCode, header};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

/// The grant for `origins`, built from the product's parsed origins without credentials.
fn policy(origins: CorsAllowedOrigins) -> RuntimeCorsPolicy {
    RuntimeCorsPolicy {
        grant: CorsGrant::new(origins, CorsCredentials::Refused)
            .expect("every origin without credentials is valid"),
        max_age_secs: 600,
        public_origins: aster_forge_utils::url::PublicSiteOrigins::default(),
    }
}

/// A listed-origin policy granting what `credentials` says.
fn listed_with(origins: Vec<&str>, credentials: CorsCredentials) -> RuntimeCorsPolicy {
    RuntimeCorsPolicy {
        grant: CorsGrant::List {
            origins: origins.into_iter().map(str::to_owned).collect(),
            credentials,
        },
        max_age_secs: 600,
        public_origins: aster_forge_utils::url::PublicSiteOrigins::default(),
    }
}
fn config(policy: RuntimeCorsPolicy) -> RuntimeCorsConfig {
    let policy = Arc::new(policy);
    RuntimeCorsConfig::new(
        move |_| Ok(policy.clone()),
        |path| path == "/public",
        |error| {
            let status = match error.kind() {
                CorsMiddlewareErrorKind::InvalidRequest => StatusCode::BAD_REQUEST,
                CorsMiddlewareErrorKind::InvalidResponse
                | CorsMiddlewareErrorKind::InvalidPolicy => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (status, format!("{:?}", error.kind())).into_response()
        },
    )
    .allowed_methods(["GET", "POST", "OPTIONS"])
    .allowed_headers(["Content-Type", "X-CSRF-Token"])
    .exposed_headers(["x-request-id", "content-length"])
}
fn listed() -> RuntimeCorsConfig {
    config(listed_with(
        vec!["https://panel.example.com"],
        CorsCredentials::Allowed,
    ))
}
fn app(config: RuntimeCorsConfig) -> Router {
    Router::new()
        .fallback(any(|| async { "called" }))
        .layer(middleware::from_fn_with_state(config, runtime_cors))
}
fn request(method: &str, origin: &str) -> http::request::Builder {
    Request::builder().method(method).header("origin", origin)
}
async fn send(router: Router, builder: http::request::Builder) -> Response {
    router
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap()
}
async fn body(response: Response) -> String {
    String::from_utf8(to_bytes(response.into_body(), 4096).await.unwrap().to_vec()).unwrap()
}

#[tokio::test]
async fn preflight_allows_case_insensitive_header_names_and_does_not_call_handler() {
    let response = send(
        app(listed()),
        request("OPTIONS", "https://panel.example.com")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .header(
                header::ACCESS_CONTROL_REQUEST_HEADERS,
                "content-type, X-Csrf-Token",
            ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "https://panel.example.com"
    );
    assert_eq!(
        response.headers()[header::ACCESS_CONTROL_ALLOW_CREDENTIALS],
        "true"
    );
    assert_eq!(response.headers()[header::ACCESS_CONTROL_MAX_AGE], "600");
    assert_eq!(
        response.headers()[header::ACCESS_CONTROL_ALLOW_METHODS],
        "GET, POST, OPTIONS"
    );
    assert_eq!(
        response.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS],
        "Content-Type, X-CSRF-Token"
    );
    for name in [
        "Origin",
        "Access-Control-Request-Method",
        "Access-Control-Request-Headers",
    ] {
        assert!(
            response.headers()[header::VARY]
                .to_str()
                .unwrap()
                .contains(name)
        );
    }
    assert_eq!(body(response).await, "");
}

#[tokio::test]
async fn preflight_and_actual_requests_deny_disallowed_origins_methods_or_headers() {
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    for builder in [
        request("POST", "https://evil.example.com"),
        request("OPTIONS", "https://evil.example.com")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST"),
        request("OPTIONS", "https://panel.example.com")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "DELETE"),
        request("OPTIONS", "https://panel.example.com")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "x-secret"),
    ] {
        let response = logs.capture_future(send(app(listed()), builder)).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(response.headers().contains_key(header::VARY));
        assert!(
            !response
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        );
    }
    // One DEBUG event per refusal with its reason, never the Origin value.
    let reasons: Vec<_> = logs
        .events()
        .iter()
        .filter(|event| event.message == "CORS refused the request")
        .map(|event| {
            assert_eq!(event.level, aster_forge_logging::Level::Debug);
            event.field("reason").unwrap().to_owned()
        })
        .collect();
    assert_eq!(
        reasons,
        [
            "origin_not_allowed",
            "origin_not_allowed",
            "method_not_allowed",
            "headers_not_allowed"
        ]
    );
    assert!(!logs.text().contains("evil.example.com"));
    assert!(!logs.text().contains("x-secret"));
}

/// `Any` without credentials stays legal: the wildcard grant, no credentials header.
#[tokio::test]
async fn any_origin_without_credentials_sends_the_wildcard() {
    let response = send(
        app(config(policy(CorsAllowedOrigins::Any))),
        request("GET", "https://panel.example.com"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
    assert!(
        !response
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
    );
    assert_eq!(
        response.headers()[header::ACCESS_CONTROL_EXPOSE_HEADERS],
        "x-request-id, content-length"
    );
    assert_eq!(body(response).await, "called");
}

#[tokio::test]
async fn inactive_policy_absent_origin_and_exempt_path_pass_through_without_parsing() {
    for policy in [
        policy(CorsAllowedOrigins::None),
        RuntimeCorsPolicy {
            grant: CorsGrant::Disabled,
            ..policy(CorsAllowedOrigins::Any)
        },
    ] {
        let response = send(
            app(config(policy)),
            Request::builder().header("origin", HeaderValue::from_bytes(&[0xff]).unwrap()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            !response
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        );
    }
    for builder in [Request::builder(), request("GET", "null").uri("/public")] {
        let response = send(app(listed()), builder).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            !response
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        );
    }
}

#[tokio::test]
async fn runtime_policy_changes_take_effect_on_the_same_router() {
    let current = Arc::new(Mutex::new(policy(CorsAllowedOrigins::List(vec![
        "https://one.example.com".into(),
    ]))));
    let state = Arc::clone(&current);
    let config = RuntimeCorsConfig::new(
        move |_| Ok(Arc::new(state.lock().unwrap().clone())),
        |_| false,
        |_| StatusCode::BAD_REQUEST.into_response(),
    );
    let router = app(config);
    assert_eq!(
        send(router.clone(), request("GET", "https://one.example.com"))
            .await
            .status(),
        StatusCode::OK
    );
    *current.lock().unwrap() = policy(CorsAllowedOrigins::List(vec![
        "https://two.example.com".into(),
    ]));
    assert_eq!(
        send(router.clone(), request("GET", "https://one.example.com"))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(router, request("GET", "https://two.example.com"))
            .await
            .headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "https://two.example.com"
    );
}

#[tokio::test]
async fn additional_scheme_requires_an_exact_full_origin_match() {
    let config = config(listed_with(
        vec!["chrome-extension://first-extension"],
        CorsCredentials::Allowed,
    ))
    .additional_origin_schemes(["chrome-extension"]);
    let router = app(config);
    assert_eq!(
        send(
            router.clone(),
            request("GET", "chrome-extension://first-extension")
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        send(router, request("GET", "chrome-extension://other-extension"))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
}

/// The origin the client-address middleware resolves for a request to `host` over HTTP.
fn origin_of(host: &str) -> aster_forge_utils::url::RequestOrigin {
    aster_forge_utils::net::TrustedProxies::default().request_origin(
        std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 7)),
        aster_forge_utils::net::OriginFields {
            scheme: aster_forge_utils::net::Scheme::Http,
            host: Some(host),
            forwarded_proto: None,
            forwarded_host: None,
        },
    )
}

#[tokio::test]
async fn same_origin_bypass_is_the_configured_public_origins_only() {
    let with_site = || {
        config(RuntimeCorsPolicy {
            public_origins: r#"["http://api.example.com"]"#.parse().unwrap(),
            ..policy(CorsAllowedOrigins::List(vec![
                "https://panel.example.com".into(),
            ]))
        })
    };
    // A configured public origin passes without a policy match, and gets no CORS headers.
    let response = send(
        app(with_site()),
        request("GET", "http://api.example.com").header("host", "api.example.com"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        !response
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
    );
    assert!(
        response.headers()[header::VARY]
            .to_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("origin"),
        "a public-origin Pass response must carry Vary: Origin"
    );
    // DNS rebinding: the attacker's page sends a matching `Origin` and `Host`, and the
    // client-address middleware resolves that same origin. Neither counts.
    let rebinding = "http://rebind.attacker:8080";
    let response = send(
        app(with_site()).layer(axum::Extension(origin_of("rebind.attacker:8080"))),
        request("GET", rebinding)
            .header("host", "rebind.attacker:8080")
            .header("x-forwarded-host", "rebind.attacker:8080"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    // No public origin configured: the bypass is off and the policy decides, the request's own
    // origin included.
    let response = send(
        app(listed()).layer(axum::Extension(origin_of("api.example.com"))),
        request("GET", "http://api.example.com").header("host", "api.example.com"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn vary_merges_all_values_case_insensitively_and_preserves_wildcard() {
    for wildcard in [false, true] {
        let router = Router::new()
            .route(
                "/",
                any(move || async move {
                    let mut response = "called".into_response();
                    response.headers_mut().append(
                        header::VARY,
                        HeaderValue::from_static("Accept-Encoding, origin"),
                    );
                    response.headers_mut().append(
                        header::VARY,
                        HeaderValue::from_static(if wildcard { "*" } else { "Accept-Language" }),
                    );
                    response.headers_mut().insert(
                        header::ACCESS_CONTROL_ALLOW_ORIGIN,
                        HeaderValue::from_static("https://product.example.com"),
                    );
                    response
                }),
            )
            .layer(middleware::from_fn_with_state(listed(), runtime_cors));
        let response = send(router, request("GET", "https://panel.example.com")).await;
        let values = response
            .headers()
            .get_all(header::VARY)
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect::<Vec<_>>()
            .join(", ");
        assert!(values.contains("Accept-Encoding"));
        if wildcard {
            assert!(values.contains('*'));
        } else {
            assert!(values.contains("Accept-Language"));
            assert_eq!(values.to_ascii_lowercase().matches("origin").count(), 1);
        }
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "https://product.example.com"
        );
    }
}

#[tokio::test]
async fn request_and_response_errors_keep_distinct_product_mappings() {
    for builder in [
        Request::builder().header("origin", HeaderValue::from_bytes(&[0xff]).unwrap()),
        request("GET", "null"),
        request("OPTIONS", "https://panel.example.com")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "bad name"),
    ] {
        let response = send(app(listed()), builder).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body(response).await, "InvalidRequest");
    }
    let response = send(
        app(listed().exposed_headers(["bad\nheader"])),
        request("GET", "https://panel.example.com"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body(response).await, "InvalidResponse");
    let router = Router::new()
        .fallback(any(|| async {
            let mut response = "called".into_response();
            response
                .headers_mut()
                .insert(header::VARY, HeaderValue::from_bytes(&[0xff]).unwrap());
            response
        }))
        .layer(middleware::from_fn_with_state(listed(), runtime_cors));
    let response = send(router, request("GET", "https://panel.example.com")).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body(response).await, "InvalidResponse");
}

#[tokio::test]
async fn product_policy_resolver_errors_are_returned_unchanged() {
    let config = RuntimeCorsConfig::new(
        |_| Err((StatusCode::SERVICE_UNAVAILABLE, "policy unavailable").into_response()),
        |_| false,
        |_| StatusCode::BAD_REQUEST.into_response(),
    );
    let response = send(app(config), request("GET", "https://panel.example.com")).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body(response).await, "policy unavailable");
}

#[tokio::test]
async fn invalid_generated_preflight_headers_are_response_errors() {
    let response = send(
        app(listed().allowed_headers(["content-type", "bad\nheader"])),
        request("OPTIONS", "https://panel.example.com")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "content-type"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body(response).await, "InvalidResponse");
}
#[tokio::test]
async fn actual_response_cannot_reenable_credentials_via_handler_headers() {
    for credentials in [CorsCredentials::Refused, CorsCredentials::Allowed] {
        let router = Router::new()
            .fallback(any(|| async {
                (
                    [(header::ACCESS_CONTROL_ALLOW_CREDENTIALS, "true")],
                    "private",
                )
            }))
            .layer(middleware::from_fn_with_state(
                config(listed_with(vec!["https://panel.example.com"], credentials)),
                runtime_cors,
            ));
        let response = send(router, request("GET", "https://panel.example.com")).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "https://panel.example.com"
        );
        assert_eq!(
            response
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS),
            matches!(credentials, CorsCredentials::Allowed)
        );
        assert_eq!(body(response).await, "private");
    }
}
