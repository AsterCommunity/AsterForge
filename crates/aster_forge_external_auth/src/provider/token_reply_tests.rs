//! The `OAuth2` and OIDC drivers classify the same failed provider reply the same way (#462), and
//! the OIDC driver accepts only a verified ID token from a 200 JSON reply.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::future_not_send,
    reason = "test code: a panic fails the test"
)]

use std::collections::HashMap;
use std::sync::Arc;

use actix_web::http::StatusCode;
use actix_web::{App, HttpRequest, HttpResponse, HttpServer, web};
use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_logging::test_support::CapturedLogs;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use openidconnect::PrivateSigningKey as _;
use openidconnect::core::{CoreEdDsaPrivateSigningKey, CoreJwsSigningAlgorithm};
use serde_json::json;

use super::endpoint::{RESPONSE_MAX_BYTES, Replies, rfc_problem};
use super::oauth2::{OAuth2ProviderDriver, fetch_userinfo, oauth2_http_client};
use super::oidc::OidcProviderDriver;
use super::test_support::{INTERRUPTED_RESPONSE, OVERSIZED_RESPONSE, http_builder, serve_once};
use crate::ProviderFailureClass::{Invalid, Refused, Unavailable};
use crate::{
    ExternalAuthError, OAuth2ErrorCode, ProviderFailure, ProviderFailureClass, ProviderProblem,
    ProviderStep, Result,
    flow::{ExternalAuthCallback, ExternalAuthProfile},
    provider::{ExternalAuthProviderConfig, ExternalAuthProviderDriver, ExternalAuthProviderKind},
};

const REDIRECT_URI: &str = "http://localhost/callback";

/// The provider's key, or another one with the same key ID.
fn signing_key(seed: u8) -> CoreEdDsaPrivateSigningKey {
    // An Ed25519 PKCS #8 document is this prefix and the 32-byte seed.
    let mut der = vec![
        0x30, 0x2e, 2, 1, 0, 0x30, 5, 6, 3, 0x2b, 0x65, 0x70, 4, 0x22, 4, 0x20,
    ];
    der.extend([seed; 32]);
    let label = "PRIVATE KEY";
    let pem = format!(
        "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
        STANDARD.encode(der)
    );
    let kid = openidconnect::JsonWebKeyId::new("key".to_string());
    CoreEdDsaPrivateSigningKey::from_ed25519_pem(&pem, Some(kid)).unwrap()
}

/// An ID token for the test client, signed by `key`.
fn id_token(key: &CoreEdDsaPrivateSigningKey, issuer: &str, nonce: &str) -> String {
    // The verifier reads the system clock, so a fixed time would expire.
    let now = Clock::new(Arc::new(aster_forge_utils::time::SystemClock))
        .now_unlocked(WaitBound::NoLock)
        .unwrap()
        .timestamp();
    let claims = json!({
        "iss": issuer,
        "sub": "subject",
        "aud": "client-id",
        "iat": now,
        "exp": now + 300,
        "nonce": nonce,
    });
    let header = json!({ "alg": "EdDSA", "kid": "key" });
    let message = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    let signature = key
        .sign(&CoreJwsSigningAlgorithm::EdDsa, message.as_bytes())
        .unwrap();
    format!("{message}.{}", URL_SAFE_NO_PAD.encode(signature))
}

/// The issuer whose path names the token reply: `/{status}/{body}`.
fn issuer(request: &HttpRequest, path: &(u16, String)) -> String {
    let origin = request.connection_info().host().to_string();
    format!("http://{origin}/{}/{}", path.0, path.1)
}

/// The token endpoint: answers with the status and the body its path names.
async fn token(
    request: HttpRequest,
    path: web::Path<(u16, String)>,
    form: web::Form<HashMap<String, String>>,
) -> HttpResponse {
    let path = path.into_inner();
    let field = |name: &str| form.get(name).map(String::as_str);
    assert_eq!(field("grant_type"), Some("authorization_code"));
    assert_eq!(field("code"), Some("canary-code"));
    assert_eq!(field("code_verifier"), Some("canary-verifier"));
    assert_eq!(field("redirect_uri"), Some(REDIRECT_URI));

    let issuer = issuer(&request, &path);
    let (status, body) = path;
    let mut reply = HttpResponse::build(StatusCode::from_u16(status).unwrap());
    if status >= 400 {
        reply.insert_header(("WWW-Authenticate", "Basic realm=\"canary-realm\""));
    }
    let tokens = |seed, nonce| {
        json!({
            "access_token": "canary-token",
            "token_type": "Bearer",
            "id_token": id_token(&signing_key(seed), &issuer, nonce),
        })
    };
    match body.as_str() {
        "empty" => reply.finish(),
        "html" => reply.content_type("text/html").body("<h1>canary-page</h1>"),
        "tokens" => reply.json(tokens(1, "nonce")),
        "tokens-as-html" => reply
            .content_type("text/html")
            .body(tokens(1, "nonce").to_string()),
        "forged" => reply.json(tokens(2, "nonce")),
        "replayed" => reply.json(tokens(1, "another-nonce")),
        "no-id-token" => reply.json(json!({
            "access_token": "canary-token",
            "token_type": "Bearer",
        })),
        code => reply.json(json!({
            "error": code,
            "error_description": "canary-description",
        })),
    }
}

async fn discovery(request: HttpRequest, path: web::Path<(u16, String)>) -> HttpResponse {
    let issuer = issuer(&request, &path.into_inner());
    HttpResponse::Ok().json(json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/authorize"),
        "token_endpoint": format!("{issuer}/token"),
        "jwks_uri": format!("{issuer}/jwks"),
        "response_types_supported": ["code"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["EdDSA"],
    }))
}

async fn jwks() -> HttpResponse {
    HttpResponse::Ok().json(json!({ "keys": [signing_key(1).as_verification_key()] }))
}

/// Starts the provider and returns its origin.
fn start_provider() -> (String, actix_web::dev::ServerHandle) {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = HttpServer::new(|| {
        App::new().service(
            web::scope("/{status}/{body}")
                .route(
                    "/.well-known/openid-configuration",
                    web::get().to(discovery),
                )
                .route("/jwks", web::get().to(jwks))
                .route("/token", web::post().to(token)),
        )
    })
    .workers(2)
    .listen(listener)
    .unwrap()
    .run();
    let handle = server.handle();
    tokio::spawn(server);
    (origin, handle)
}

fn provider(
    origin: &str,
    client: &aster_forge_http::HttpClient,
    status: u16,
    body: &str,
) -> ExternalAuthProviderConfig {
    let base = format!("{origin}/{status}/{body}");
    let mut provider = crate::provider::test_support::tests_for_transport_config();
    provider.token_url = Some(format!("{base}/token"));
    provider.issuer_url = Some(base);
    provider.outbound_http_client = Some(client.clone());
    provider
}

/// Every driver with its own token exchange (Google's is the OIDC driver's, GitHub's the `OAuth2`
/// driver's).
fn drivers() -> Vec<Box<dyn ExternalAuthProviderDriver>> {
    let oidc: Box<dyn ExternalAuthProviderDriver> = Box::new(OidcProviderDriver::new());
    let oauth2: Box<dyn ExternalAuthProviderDriver> = Box::new(OAuth2ProviderDriver::new());
    #[cfg(feature = "microsoft")]
    let microsoft: Box<dyn ExternalAuthProviderDriver> =
        Box::new(super::microsoft::MicrosoftProviderDriver::new());
    Vec::from([
        oidc,
        oauth2,
        #[cfg(feature = "microsoft")]
        microsoft,
    ])
}

fn callback() -> ExternalAuthCallback {
    ExternalAuthCallback {
        code: "canary-code".to_string(),
        nonce: Some("nonce".to_string()),
        pkce_verifier: Some("canary-verifier".to_string()),
        redirect_uri: REDIRECT_URI.to_string(),
    }
}

/// Exchanges the callback; whatever the outcome, no secret and no provider text is rendered.
async fn exchange(
    driver: &dyn ExternalAuthProviderDriver,
    provider: &ExternalAuthProviderConfig,
) -> Result<ExternalAuthProfile> {
    unrendered(driver.exchange_callback(provider, callback())).await
}

/// Runs a sign-in; whatever the outcome, no secret and no provider text is rendered, and the
/// step is logged.
async fn unrendered(
    sign_in: impl Future<Output = Result<ExternalAuthProfile>>,
) -> Result<ExternalAuthProfile> {
    let logs = CapturedLogs::new();
    let result = logs.capture_future(sign_in).await;
    let rendered = format!("{result:?} {}", logs.text());
    assert!(rendered.contains("external auth provider step finished"));
    assert!(!rendered.contains("canary"), "{rendered}");
    result
}

fn provider_failure<T: std::fmt::Debug>(result: Result<T>) -> ProviderFailure {
    match result {
        Err(ExternalAuthError::Provider(failure)) => failure,
        other => panic!("expected a provider failure: {other:?}"),
    }
}

/// What a driver reports for a failed reply: RFC 6749 alone, except Microsoft's own code for a
/// wrong registration.
fn expected(
    kind: ExternalAuthProviderKind,
    status: u16,
    body: &'static str,
) -> (ProviderProblem, ProviderFailureClass) {
    let reply_status = (status != 200).then_some(status);
    if kind == ExternalAuthProviderKind::Microsoft && body == "invalid_resource" {
        let problem = ProviderProblem::Misconfigured {
            status: reply_status,
            code: Some(body),
        };
        return (problem, Invalid);
    }
    let error_code = match body {
        "html" | "empty" => None,
        code => Some(OAuth2ErrorCode::parse(code)),
    };
    let problem = match (reply_status, error_code) {
        (None, None) => ProviderProblem::InvalidResponse,
        (None, error_code) => ProviderProblem::Refused { error_code },
        (Some(status), error_code) => ProviderProblem::Status { status, error_code },
    };
    let is_outage = matches!(status, 429 | 500 | 502 | 503);
    let class = match error_code {
        Some(OAuth2ErrorCode::InvalidGrant | OAuth2ErrorCode::InvalidToken) => Refused,
        Some(OAuth2ErrorCode::ServerError) => Unavailable,
        _ if is_outage => Unavailable,
        Some(_) => Refused,
        None => Invalid,
    };
    (problem, class)
}

async fn assert_failed_exchange(
    driver: Box<dyn ExternalAuthProviderDriver>,
    provider: ExternalAuthProviderConfig,
    status: u16,
    body: &'static str,
) {
    let case = format!("{:?} {status} {body}", driver.kind());
    let failure = provider_failure(exchange(driver.as_ref(), &provider).await);
    assert_eq!(failure.step(), ProviderStep::TokenExchange, "{case}");
    assert_eq!(
        (failure.problem(), failure.class()),
        expected(driver.kind(), status, body),
        "{case}"
    );
    // The provider's text is in the never-log reply only.
    assert!(!failure.to_string().contains("canary"), "{case}");
    let is_document = !matches!(body, "html" | "empty");
    let reply = failure.reply().cloned().unwrap_or_default();
    assert_eq!(
        reply.description(),
        is_document.then_some("canary-description"),
        "{case}"
    );
    assert_eq!(
        reply.www_authenticate(),
        (status >= 400).then_some("Basic realm=\"canary-realm\""),
        "{case}"
    );
}

/// Every failed reply, for every driver, at the same time through one shared client: no sign-in
/// reports another one's status. GitHub's four codes (which it sends with 200) are only `Other` to
/// these drivers: GitHub's own rules belong to the GitHub driver. Microsoft's `invalid_resource` is
/// `Misconfigured` for the Microsoft driver only; its `consent_required` is a refusal.
#[actix_web::test]
async fn concurrent_exchanges_classify_each_reply_the_same_way_in_every_driver() {
    let (origin, handle) = start_provider();
    let client = http_builder().no_proxy().build().unwrap();
    let mut exchanges = Vec::new();
    for status in [200, 400, 401, 429, 500, 502, 503] {
        for body in [
            "html",
            "empty",
            "invalid_grant",
            "server_error",
            "incorrect_client_credentials",
            "redirect_uri_mismatch",
            "bad_verification_code",
            "unverified_user_email",
            "invalid_token",
            "invalid_resource",
            "consent_required",
        ] {
            for driver in drivers() {
                exchanges.push(actix_web::rt::spawn(assert_failed_exchange(
                    driver,
                    provider(&origin, &client, status, body),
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

/// Google's rule reads the provider configuration it was built with: `invalid_request` from a
/// client without a secret is the configuration (Google requires one for a web client), from one
/// with a secret a refusal. The generic OIDC driver does not apply Google's rule.
#[cfg(feature = "google")]
#[actix_web::test]
async fn google_reads_invalid_request_without_a_client_secret_as_misconfigured() {
    let (origin, handle) = start_provider();
    let client = http_builder().no_proxy().build().unwrap();
    let misconfigured = ProviderProblem::Misconfigured {
        status: Some(400),
        code: Some("invalid_request"),
    };
    let refused = ProviderProblem::Status {
        status: 400,
        error_code: Some(OAuth2ErrorCode::InvalidRequest),
    };
    for (secret, problem, class) in [
        (None, misconfigured, Invalid),
        (Some(""), misconfigured, Invalid),
        (Some("canary-secret"), refused, Refused),
    ] {
        let mut provider = provider(&origin, &client, 400, "invalid_request");
        provider.client_secret = secret.map(str::to_string);
        let google = unrendered(super::google::exchange_google(&provider, callback())).await;
        let failure = provider_failure(google);
        assert_eq!(failure.step(), ProviderStep::TokenExchange);
        assert_eq!(
            (failure.problem(), failure.class()),
            (problem, class),
            "{secret:?}"
        );
        let generic = provider_failure(exchange(&OidcProviderDriver::new(), &provider).await);
        assert_eq!((generic.problem(), generic.class()), (refused, Refused));
    }
    // Any other code is read by RFC 6749.
    let mut provider = provider(&origin, &client, 400, "invalid_grant");
    provider.client_secret = None;
    let failure =
        provider_failure(unrendered(super::google::exchange_google(&provider, callback())).await);
    assert_eq!(failure.class(), Refused);
    handle.stop(true).await;
}

/// The OIDC driver signs in only with a 200 JSON reply whose ID token passes verification.
#[actix_web::test]
async fn oidc_accepts_only_a_200_json_reply_with_a_verified_id_token() {
    let (origin, handle) = start_provider();
    let client = http_builder().no_proxy().build().unwrap();
    let driver = OidcProviderDriver::new();

    let accepted = provider(&origin, &client, 200, "tokens");
    let profile = exchange(&driver, &accepted).await.unwrap();
    assert_eq!(profile.subject, "subject");
    assert_eq!(Some(profile.identity_namespace), accepted.issuer_url);

    let invalid = ProviderProblem::InvalidResponse;
    let missing = ProviderProblem::MissingField { field: "id_token" };
    let rejected = ProviderProblem::IdTokenRejected;
    for (status, body, problem, class) in [
        (201, "tokens", invalid, Invalid),
        (200, "tokens-as-html", invalid, Invalid),
        (200, "no-id-token", missing, Invalid),
        (200, "forged", rejected, Refused),
        (200, "replayed", rejected, Refused),
    ] {
        let provider = provider(&origin, &client, status, body);
        let failure = provider_failure(exchange(&driver, &provider).await);
        assert_eq!(
            (failure.problem(), failure.class()),
            (problem, class),
            "{status} {body}"
        );
    }
    handle.stop(true).await;
}

/// A response as reqwest returns it, with an optional `WWW-Authenticate`.
fn response(status: u16, challenge: Option<&str>, body: impl Into<Vec<u8>>) -> reqwest::Response {
    let mut response = openidconnect::http::Response::builder().status(status);
    if let Some(challenge) = challenge {
        response = response.header("WWW-Authenticate", challenge);
    }
    response.body(body.into()).unwrap().into()
}

async fn token_reply_problem(response: reqwest::Response) -> Option<ProviderProblem> {
    let provider = crate::provider::test_support::tests_for_transport_config();
    let failure = Replies::new(&provider, rfc_problem)
        .token_reply(response)
        .await
        .err()?;
    assert_eq!(failure.step(), ProviderStep::TokenExchange);
    Some(failure.problem())
}

/// Only an error document without an access token is a refusal; anything else goes on to the
/// driver's own parser.
#[tokio::test]
async fn a_success_reply_is_refused_only_by_an_error_without_a_token() {
    let refused = ProviderProblem::Refused {
        error_code: Some(OAuth2ErrorCode::InvalidGrant),
    };
    for (body, expected) in [
        (r#"{"access_token":"t","error":"invalid_grant"}"#, None),
        (
            r#"{"access_token":null,"error":"invalid_grant"}"#,
            Some(refused),
        ),
        (r#"{"error":"invalid_grant"}"#, Some(refused)),
        (r#"{"error":""}"#, None),
        (r#"{"error":" "}"#, None),
    ] {
        assert_eq!(
            token_reply_problem(response(200, None, body)).await,
            expected,
            "{body}"
        );
    }
    let blank = token_reply_problem(response(400, None, r#"{"error":" "}"#)).await;
    assert_eq!(
        blank,
        Some(ProviderProblem::Status {
            status: 400,
            error_code: None
        })
    );
}

/// `insufficient_scope` counts from the body and from `WWW-Authenticate` alike.
#[tokio::test]
async fn insufficient_scope_is_read_from_the_body_and_the_challenge() {
    let scope = Some(OAuth2ErrorCode::InsufficientScope);
    for (challenge, body, error_code) in [
        (None, r#"{"error":"insufficient_scope"}"#, scope),
        (Some(r#"Bearer error="insufficient_scope""#), "", scope),
        (
            Some(r#"Basic realm="a, \"b", bearer realm="x", Error=insufficient_scope"#),
            r#"{"error":"invalid_token"}"#,
            scope,
        ),
        (
            Some(r#"Bearer realm="a, error=insufficient_scope, b""#),
            "",
            None,
        ),
        (
            Some(r#"Bearer realm="\", error=insufficient_scope, b""#),
            "",
            None,
        ),
        (
            Some(r#"Bearer error_description="insufficient_scope""#),
            "",
            None,
        ),
    ] {
        assert_eq!(
            token_reply_problem(response(403, challenge, body)).await,
            Some(ProviderProblem::Status {
                status: 403,
                error_code
            }),
            "{challenge:?} {body}"
        );
    }
}

/// A resource server's challenge carries the RFC 6750 code: `invalid_token` in the header alone
/// is a refusal, as in the body. Only RFC 6750's codes in the challenge decide before the body.
#[tokio::test]
async fn the_challenge_error_decides_before_the_body() {
    use OAuth2ErrorCode::{InvalidGrant, InvalidRequest, InvalidToken};
    for (challenge, body, error_code, class) in [
        (
            r#"Bearer error="invalid_token""#,
            "",
            Some(InvalidToken),
            Refused,
        ),
        (
            r#"Bearer realm="api", error=invalid_token, error_description="expired""#,
            "",
            Some(InvalidToken),
            Refused,
        ),
        (
            r#"Bearer error="invalid_token""#,
            r#"{"error":"invalid_client"}"#,
            Some(InvalidToken),
            Refused,
        ),
        (
            r#"Bearer error="invalid_request""#,
            "",
            Some(InvalidRequest),
            Refused,
        ),
        // Not an RFC 6750 challenge code: the body decides.
        (r#"Bearer error="invalid_grant""#, "", None, Invalid),
        (
            r#"Bearer error="canary""#,
            r#"{"error":"invalid_grant"}"#,
            Some(InvalidGrant),
            Refused,
        ),
    ] {
        let problem = token_reply_problem(response(401, Some(challenge), body))
            .await
            .unwrap();
        assert_eq!(
            problem,
            ProviderProblem::Status {
                status: 401,
                error_code
            },
            "{challenge} {body}"
        );
        let failure = ProviderFailure::new(ProviderStep::Userinfo, problem);
        assert_eq!(failure.class(), class, "{challenge} {body}");
    }
}

/// A body over the limit keeps an error status; a body that is cut short is a request that did
/// not complete, whatever the status.
#[tokio::test]
async fn unreadable_bodies_are_classified_the_same_way_at_every_step() {
    const OVERSIZED_OUTAGE: &[u8] =
        b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 4194304\r\nConnection: close\r\n\r\n<";
    const INTERRUPTED_OUTAGE: &[u8] =
        b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 64\r\nConnection: close\r\n\r\n<";
    const INTERRUPTED_REFUSAL: &[u8] =
        b"HTTP/1.1 400 Bad Request\r\nContent-Length: 64\r\nConnection: close\r\n\r\n{";
    let outage = ProviderProblem::Status {
        status: 502,
        error_code: None,
    };
    let mut provider = crate::provider::test_support::tests_for_transport_config();
    provider.outbound_http_client = Some(http_builder().no_proxy().build().unwrap());
    let client = oauth2_http_client(&provider).unwrap();
    for (reply, expected) in [
        (OVERSIZED_OUTAGE, outage),
        (INTERRUPTED_OUTAGE, ProviderProblem::Request),
        (INTERRUPTED_REFUSAL, ProviderProblem::Request),
        (OVERSIZED_RESPONSE, ProviderProblem::InvalidResponse),
        (INTERRUPTED_RESPONSE, ProviderProblem::Request),
    ] {
        let response = client.get(serve_once(reply).await).send().await.unwrap();
        assert_eq!(token_reply_problem(response).await, Some(expected));

        provider.userinfo_url = Some(serve_once(reply).await);
        let failure =
            provider_failure(fetch_userinfo(&client, &provider, "token", rfc_problem).await);
        assert_eq!(failure.problem(), expected);
    }
    // The limit is exact.
    let long = vec![b' '; RESPONSE_MAX_BYTES + 1];
    assert_eq!(
        token_reply_problem(response(200, None, long)).await,
        Some(ProviderProblem::InvalidResponse)
    );
}
