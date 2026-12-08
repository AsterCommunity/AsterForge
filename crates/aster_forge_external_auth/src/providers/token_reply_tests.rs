//! The `OAuth2` and OIDC drivers classify the same provider reply the same way (#462).

use actix_web::http::StatusCode;
use actix_web::{App, HttpResponse, HttpServer, web};
use aster_forge_logging::test_support::CapturedLogs;

use super::oauth2::{OAuth2ProviderDriver, fetch_userinfo, oauth2_http_client};
use super::oidc::OidcProviderDriver;
use super::test_support::{INTERRUPTED_RESPONSE, OVERSIZED_RESPONSE, http_builder, serve_once};
use crate::ProviderFailureClass::{Invalid, Refused, Unavailable};
use crate::{
    ExternalAuthCallback, ExternalAuthError, ExternalAuthProviderConfig,
    ExternalAuthProviderDriver, OAuth2ErrorCode, ProviderFailureClass, ProviderProblem,
    ProviderStep,
};

/// The token endpoint: answers with the status and the body its path names.
async fn token(path: web::Path<(u16, String)>) -> HttpResponse {
    let (status, body) = path.into_inner();
    let mut reply = HttpResponse::build(StatusCode::from_u16(status).unwrap());
    match body.as_str() {
        "empty" => reply.finish(),
        "html" => reply.content_type("text/html").body("<h1>canary-page</h1>"),
        code => reply.json(serde_json::json!({
            "error": code,
            "error_description": "canary-description",
        })),
    }
}

async fn discovery(
    request: actix_web::HttpRequest,
    path: web::Path<(u16, String)>,
) -> HttpResponse {
    let origin = format!("http://{}", request.connection_info().host());
    let (status, body) = path.into_inner();
    let issuer = format!("{origin}/{status}/{body}");
    HttpResponse::Ok().json(serde_json::json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/authorize"),
        "token_endpoint": format!("{issuer}/token"),
        "jwks_uri": format!("{origin}/jwks"),
        "response_types_supported": ["code"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["RS256"],
    }))
}

async fn jwks() -> HttpResponse {
    HttpResponse::Ok().json(serde_json::json!({ "keys": [] }))
}

/// What both drivers report for a reply.
fn expected(status: u16, body: &str) -> (ProviderProblem, ProviderFailureClass) {
    let error_code = match body {
        "invalid_grant" => Some(OAuth2ErrorCode::InvalidGrant),
        "server_error" => Some(OAuth2ErrorCode::ServerError),
        "bad_verification_code" => Some(OAuth2ErrorCode::Other),
        _ => None,
    };
    let problem = match (status, error_code) {
        (200, None) => ProviderProblem::InvalidResponse,
        (200, error_code) => ProviderProblem::Refused { error_code },
        _ => ProviderProblem::Status { status, error_code },
    };
    let class = match (body, status) {
        ("invalid_grant", _) => Refused,
        ("server_error", _) | (_, 429 | 500 | 502 | 503) => Unavailable,
        ("bad_verification_code", _) => Refused,
        _ => Invalid,
    };
    (problem, class)
}

async fn assert_exchange(
    driver: Box<dyn ExternalAuthProviderDriver>,
    provider: ExternalAuthProviderConfig,
    status: u16,
    body: &'static str,
) {
    let case = format!("{:?} {status} {body}", driver.kind());
    let logs = CapturedLogs::new();
    let error = logs
        .capture_future(driver.exchange_callback(
            &provider,
            ExternalAuthCallback {
                code: "canary-code".to_string(),
                nonce: Some("nonce".to_string()),
                pkce_verifier: Some("canary-verifier".to_string()),
                redirect_uri: "http://localhost/callback".to_string(),
            },
        ))
        .await
        .expect_err("the exchange fails");
    let ExternalAuthError::Provider(failure) = &error else {
        panic!("{case}: expected a provider failure: {error:?}");
    };
    assert_eq!(failure.step(), ProviderStep::TokenExchange, "{case}");
    assert_eq!(
        (failure.problem(), failure.class()),
        expected(status, body),
        "{case}"
    );
    // The error document's text is in the never-log reply only; a page or an empty body has none.
    let is_document = !matches!(body, "html" | "empty");
    assert_eq!(
        failure.reply().and_then(crate::ProviderReply::description),
        is_document.then_some("canary-description"),
        "{case}"
    );
    let rendered = format!("{error} {error:?} {}", logs.text());
    assert!(rendered.contains("external auth provider step finished"));
    assert!(!rendered.contains("canary"), "{case}: {rendered}");
}

/// Every reply, for both drivers, at the same time through one shared client: no sign-in reports
/// another one's status.
#[actix_web::test]
async fn concurrent_exchanges_classify_each_reply_the_same_way_in_both_drivers() {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = HttpServer::new(|| {
        App::new()
            .route("/jwks", web::get().to(jwks))
            .route(
                "/{status}/{body}/.well-known/openid-configuration",
                web::get().to(discovery),
            )
            .route("/{status}/{body}/token", web::post().to(token))
    })
    .workers(2)
    .listen(listener)
    .unwrap()
    .run();
    let handle = server.handle();
    tokio::spawn(server);

    let client = http_builder().no_proxy().build().unwrap();
    let mut exchanges = Vec::new();
    for status in [200, 400, 401, 429, 500, 502, 503] {
        for body in [
            "invalid_grant",
            "server_error",
            "bad_verification_code",
            "html",
            "empty",
        ] {
            let base = format!("{origin}/{status}/{body}");
            let mut provider = crate::registry::tests_for_transport_config();
            provider.issuer_url = Some(base.clone());
            provider.token_url = Some(format!("{base}/token"));
            provider.outbound_http_client = Some(client.clone());
            let drivers: [Box<dyn ExternalAuthProviderDriver>; 2] = [
                Box::new(OidcProviderDriver::new()),
                Box::new(OAuth2ProviderDriver::new()),
            ];
            for driver in drivers {
                exchanges.push(actix_web::rt::spawn(assert_exchange(
                    driver,
                    provider.clone(),
                    status,
                    body,
                )));
            }
        }
    }
    for exchange in exchanges {
        exchange.await.unwrap();
    }
    handle.stop(true).await;
}

/// An error status counts even when its body is too long or cut short; a success body that is
/// cut short is a request that did not complete.
#[tokio::test]
async fn an_unreadable_body_does_not_hide_the_status() {
    const OVERSIZED_OUTAGE: &[u8] =
        b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 4194304\r\nConnection: close\r\n\r\n<";
    const INTERRUPTED_OUTAGE: &[u8] =
        b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 64\r\nConnection: close\r\n\r\n<";
    let outage = ProviderProblem::Status {
        status: 502,
        error_code: None,
    };
    for (response, expected) in [
        (OVERSIZED_OUTAGE, outage),
        (INTERRUPTED_OUTAGE, outage),
        (OVERSIZED_RESPONSE, ProviderProblem::InvalidResponse),
        (INTERRUPTED_RESPONSE, ProviderProblem::Request),
    ] {
        let mut provider = crate::registry::tests_for_transport_config();
        provider.userinfo_url = Some(serve_once(response).await);
        provider.outbound_http_client = Some(http_builder().no_proxy().build().unwrap());
        let client = oauth2_http_client(&provider).unwrap();
        let error = fetch_userinfo(&client, &provider, "token")
            .await
            .expect_err("userinfo fails");
        let ExternalAuthError::Provider(failure) = &error else {
            panic!("expected a provider failure: {error:?}");
        };
        assert_eq!(failure.problem(), expected);
    }
}
