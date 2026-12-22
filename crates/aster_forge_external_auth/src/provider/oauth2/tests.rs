//! Tests of the generic `OAuth2` driver.
#![expect(clippy::future_not_send, reason = "test code: a panic fails the test")]

use super::*;
use crate::{ExternalAuthFieldProblem, ProviderProblem, ProviderStep};

fn provider() -> ExternalAuthProviderConfig {
    ExternalAuthProviderConfig {
        id: 1,
        key: "generic".to_string(),
        provider_kind: ExternalAuthProviderKind::GenericOAuth2,
        protocol: ExternalAuthProtocol::OAuth2,
        options: crate::provider::ExternalAuthProviderOptions::default(),
        issuer_url: None,
        authorization_url: Some("https://id.example.com/oauth/authorize".to_string()),
        token_url: Some("https://id.example.com/oauth/token".to_string()),
        userinfo_url: Some("https://id.example.com/oauth/userinfo".to_string()),
        client_id: "client".to_string(),
        client_secret: None,
        scopes: OAUTH2_DEFAULT_SCOPES.to_string(),
        subject_claim: None,
        username_claim: None,
        display_name_claim: None,
        email_claim: None,
        email_verified_claim: None,
        groups_claim: None,
        avatar_url_claim: None,
        outbound_http_user_agent: None,
        #[cfg(any(feature = "oauth2", feature = "oidc"))]
        outbound_http_client: None,
    }
}

#[test]
fn profile_supports_json_pointer_and_dotted_claims() {
    let mut provider = provider();
    provider.subject_claim = Some("/user/id".to_string());
    provider.username_claim = Some("user.login".to_string());
    provider.email_claim = Some("mail.primary".to_string());
    provider.email_verified_claim = Some("mail.verified".to_string());
    let userinfo = serde_json::json!({
        "user": { "id": 123, "login": "octo" },
        "mail": { "primary": "octo@example.com", "verified": "true" },
        "name": "Octo Cat"
    });

    let profile = profile_from_userinfo(&provider, &userinfo).expect("profile should parse");

    assert_eq!(profile.subject, "123");
    assert_eq!(profile.email.as_deref(), Some("octo@example.com"));
    assert_eq!(
        profile.email_verification,
        crate::flow::EmailVerification::Verified
    );
    assert_eq!(profile.preferred_username.as_deref(), Some("octo"));
}

#[test]
fn profile_defaults_unverified_when_claim_is_missing() {
    let userinfo = serde_json::json!({
        "id": "github-1",
        "email": "user@example.com"
    });

    let profile = profile_from_userinfo(&provider(), &userinfo).expect("profile should parse");

    assert_eq!(profile.subject, "github-1");
    assert_eq!(
        profile.email_verification,
        crate::flow::EmailVerification::Unverified
    );
}

#[test]
fn validate_url_rejects_non_http_schemes() {
    let err = validate_url("file:///tmp/token", "token_url")
        .expect_err("non-http OAuth2 URL should be rejected");

    assert!(
        matches!(
            err,
            ExternalAuthError::InvalidInput {
                field: "token_url",
                problem: ExternalAuthFieldProblem::NotHttpScheme,
            }
        ),
        "{err:?}"
    );
    assert_eq!(err.to_string(), "token_url must use http or https");
}

#[test]
fn pkce_verifier_uses_valid_rfc7636_shape() {
    let verifier = AuthorizationRequest::generate()
        .unwrap()
        .pkce_verifier()
        .to_owned();

    assert!(verifier.len() >= 43);
    assert!(verifier.len() <= 128);
    assert!(
        verifier
            .chars()
            .all(|ch| { ch.is_ascii_alphanumeric() || matches!(ch, '-' | '.' | '_' | '~') })
    );
}

/// The S256 challenge the provider checks the verifier against is pinned to RFC 7636 appendix B:
/// unpadded base64url of the SHA-256 of the verifier's ASCII bytes.
#[test]
fn pkce_challenge_matches_rfc7636_appendix_b() {
    assert_eq!(
        aster_forge_oauth::oauth2::pkce_s256("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk")
            .unwrap(),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
}

#[actix_web::test]
async fn oauth2_http_client_uses_default_crate_user_agent_when_app_value_is_missing() {
    let user_agent = observed_user_agent(None).await;

    assert_eq!(user_agent.as_deref(), Some(crate::OUTBOUND_HTTP_USER_AGENT));
}

#[actix_web::test]
async fn oauth2_http_client_uses_application_user_agent() {
    let user_agent = observed_user_agent(Some("AsterYggdrasil/0.1.0-beta.1")).await;

    assert_eq!(user_agent.as_deref(), Some("AsterYggdrasil/0.1.0-beta.1"));
}

#[actix_web::test]
async fn oauth2_http_client_falls_back_for_blank_application_user_agent() {
    let user_agent = observed_user_agent(Some(" \t\n ")).await;

    assert_eq!(user_agent.as_deref(), Some(crate::OUTBOUND_HTTP_USER_AGENT));
}

async fn observed_user_agent(configured_user_agent: Option<&str>) -> Option<String> {
    use actix_web::{App, HttpRequest, HttpResponse, HttpServer, web};

    async fn echo_user_agent(req: HttpRequest) -> HttpResponse {
        let user_agent = req
            .headers()
            .get("User-Agent")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        HttpResponse::Ok().json(user_agent)
    }

    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("listener should bind");
    let addr = listener
        .local_addr()
        .expect("listener local address should resolve");
    let server = HttpServer::new(|| App::new().route("/", web::get().to(echo_user_agent)))
        .listen(listener)
        .expect("server should listen")
        .run();
    let handle = server.handle();
    actix_web::rt::spawn(server);

    let mut provider = provider();
    provider.outbound_http_user_agent = configured_user_agent.map(str::to_string);
    let http_client = oauth2_http_client(&provider).expect("HTTP client should build");
    let response = http_client
        .get(format!("http://{addr}/"))
        .send()
        .await
        .expect("request should succeed");
    let user_agent = response
        .json::<Option<String>>()
        .await
        .expect("response should decode");

    handle.stop(true).await;
    user_agent
}

#[actix_web::test]
async fn userinfo_error_includes_safe_provider_diagnostics() {
    use actix_web::{App, HttpResponse, HttpServer, web};

    async fn unauthorized_userinfo() -> HttpResponse {
        HttpResponse::Unauthorized()
            .append_header((
                "WWW-Authenticate",
                r#"Bearer error="insufficient_scope", error_description="missing openid""#,
            ))
            .json(serde_json::json!({
                "error": "invalid_token",
                "error_description": "missing openid scope"
            }))
    }

    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("listener should bind");
    let addr = listener
        .local_addr()
        .expect("listener address should exist");
    let server =
        HttpServer::new(|| App::new().route("/userinfo", web::get().to(unauthorized_userinfo)))
            .listen(listener)
            .expect("mock server should listen")
            .run();
    let handle = server.handle();
    tokio::spawn(server);

    let mut provider = provider();
    provider.userinfo_url = Some(format!("http://127.0.0.1:{}/userinfo", addr.port()));
    provider.outbound_http_client = Some(
        crate::provider::test_support::http_builder()
            .build()
            .expect("HTTP client should build"),
    );
    let http_client = oauth2_http_client(&provider).expect("HTTP client should build");

    let error = fetch_userinfo(&http_client, &provider, "opaque-access-token", rfc_problem)
        .await
        .expect_err("userinfo should fail");
    let ExternalAuthError::Provider(failure) = &error else {
        panic!("expected a provider failure: {error:?}");
    };
    assert_eq!(failure.step(), ProviderStep::Userinfo);
    assert_eq!(
        failure.problem(),
        ProviderProblem::Status {
            status: 401,
            // `WWW-Authenticate` is more precise than the body here.
            error_code: Some(crate::OAuth2ErrorCode::InsufficientScope),
        }
    );
    // The reply text is kept for the administrator, behind the never-log accessor.
    let reply = failure.reply().expect("the provider sent an error reply");
    assert_eq!(reply.error(), Some("invalid_token"));
    assert_eq!(reply.description(), Some("missing openid scope"));
    assert!(
        reply
            .www_authenticate()
            .is_some_and(|value| value.starts_with("Bearer"))
    );
    // Display and Debug show the step, the status and the code, never the provider's text.
    assert_eq!(
        error.to_string(),
        "the external auth provider userinfo request failed: the provider answered HTTP 401 \
         (insufficient_scope)"
    );
    let rendered = format!("{error} {error:?}");
    assert!(!rendered.contains("missing openid"), "{rendered}");
    assert!(!rendered.contains("invalid_token"), "{rendered}");

    handle.stop(true).await;
}

mod injected_transport;
