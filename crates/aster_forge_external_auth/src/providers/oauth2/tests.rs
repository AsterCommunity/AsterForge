//! Tests of the generic `OAuth2` driver.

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
    assert!(profile.email_verified);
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
    assert!(!profile.email_verified);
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
    let verifier = build_pkce_verifier();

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
        build_pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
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
        crate::providers::test_support::http_builder()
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

mod injected_transport {
    use super::*;
    /// Serve one token response and retain the complete request for protocol assertions.
    async fn token_endpoint(
        status: &'static str,
        body: &'static str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/token", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            loop {
                let mut chunk = [0; 4096];
                let len = socket.read(&mut chunk).await.unwrap();
                assert!(len > 0);
                bytes.extend_from_slice(&chunk[..len]);
                let request = String::from_utf8_lossy(&bytes);
                if let Some(end) = request.find("\r\n\r\n") {
                    let length = request[..end]
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length: ")
                                .and_then(|value| value.parse::<usize>().ok())
                        })
                        .unwrap();
                    if bytes.len() >= end + 4 + length {
                        break;
                    }
                }
            }
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            String::from_utf8(bytes).unwrap()
        });
        (url, server)
    }

    /// One DEBUG event per step: its classification, never the code, the token, the secret or the
    /// provider's reply.
    fn assert_token_exchange_event(
        logs: &aster_forge_logging::test_support::CapturedLogs,
        provider: &ExternalAuthProviderConfig,
        failure: Option<&ProviderProblem>,
    ) {
        let events: Vec<_> = logs
            .events()
            .into_iter()
            .filter(|event| event.message == "external auth provider step finished")
            .collect();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.level, aster_forge_logging::Level::Debug);
        assert_eq!(event.field("step"), Some("token_exchange"));
        assert_eq!(
            event.field("provider_kind"),
            Some(provider.provider_kind.as_str())
        );
        match failure {
            None => assert_eq!(event.field("outcome"), Some("succeeded")),
            Some(problem) => {
                assert_eq!(event.field("outcome"), Some("failed"));
                assert_eq!(event.field("error_kind"), Some(problem.as_str()));
            }
        }
        if let Some(ProviderProblem::Status { .. }) = failure {
            assert_eq!(event.field("status"), Some("400"));
            assert_eq!(event.field("oauth2_error"), Some("invalid_grant"));
        }
        let text = logs.text();
        for secret in [
            "a+b",
            "issued-token",
            "public-token",
            "request-secret",
            "verifier",
            "localhost",
        ] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
    }

    #[tokio::test]
    async fn injected_token_exchange_preserves_form_authentication_and_validates_token_response() {
        for (secret, status, body, expected) in [
            (
                true,
                "200 OK",
                r#"{"access_token":"issued-token","token_type":"Bearer"}"#,
                Ok("issued-token"),
            ),
            (
                false,
                "200 OK",
                r#"{"access_token":"public-token"}"#,
                Ok("public-token"),
            ),
            (
                true,
                "200 OK",
                r#"{"access_token":" ","token_type":"Bearer"}"#,
                Err(ProviderProblem::MissingField {
                    field: "access_token",
                }),
            ),
            (
                true,
                "200 OK",
                r#"{"access_token":"token","token_type":"MAC"}"#,
                Err(ProviderProblem::UnsupportedTokenType),
            ),
            (
                true,
                "400 Bad Request",
                r#"{"error":"invalid_grant"}"#,
                Err(ProviderProblem::Status {
                    status: 400,
                    error_code: Some(crate::OAuth2ErrorCode::InvalidGrant),
                }),
            ),
        ] {
            let (url, server) = token_endpoint(status, body).await;
            let mut provider = crate::provider::tests_for_transport_config();
            provider.token_url = Some(url);
            provider.client_secret = secret.then(|| "request-secret".into());
            provider.outbound_http_client = Some(
                crate::providers::test_support::http_builder()
                    .no_proxy()
                    .user_agent("TokenProduct/42")
                    .build()
                    .unwrap(),
            );
            let client = oauth2_http_client(&provider).unwrap();
            let logs = aster_forge_logging::test_support::CapturedLogs::new();
            let result = logs
                .capture_future(exchange_code_for_token(
                    &client,
                    &provider,
                    "a+b &",
                    "http://localhost/callback",
                    "verifier",
                    rfc_problem,
                ))
                .await;
            assert_token_exchange_event(&logs, &provider, expected.as_ref().err());
            match (result, expected) {
                (Ok(token), Ok(expected)) => assert_eq!(token, expected),
                (Err(ExternalAuthError::Provider(failure)), Err(expected)) => {
                    assert_eq!(failure.step(), ProviderStep::TokenExchange);
                    assert_eq!(failure.problem(), expected);
                }
                other => panic!("unexpected token-exchange result: {other:?}"),
            }
            let request = server.await.unwrap();
            assert!(request.starts_with("POST /token HTTP/1.1"));
            assert!(request.contains("TokenProduct/42"));
            let form = request.split_once("\r\n\r\n").unwrap().1;
            let fields = url::form_urlencoded::parse(form.as_bytes())
                .collect::<std::collections::HashMap<_, _>>();
            assert_eq!(fields.get("code").unwrap(), "a+b &");
            assert_eq!(fields.get("code_verifier").unwrap(), "verifier");
            assert_eq!(fields.get("client_id").unwrap(), "client-id");
            assert_eq!(fields.get("grant_type").unwrap(), "authorization_code");
            assert_eq!(
                fields.get("redirect_uri").unwrap(),
                "http://localhost/callback"
            );
            if secret {
                assert_eq!(fields.get("client_secret").unwrap(), "request-secret");
            }
            assert_eq!(fields.contains_key("client_secret"), secret);
        }
    }

    #[test]
    fn invalid_fallback_ua_is_an_initialization_error_and_debug_redacts_credentials() {
        let mut provider = crate::provider::tests_for_transport_config();
        provider.outbound_http_user_agent = Some("bad\r\nua".into());
        assert!(oauth2_http_client(&provider).is_err());
        let debug = format!("{provider:?}");
        assert!(!debug.contains("client-secret"));
        assert!(debug.contains("<redacted>"));
    }

    #[tokio::test]
    async fn injected_transport_preserves_product_ua_and_redirect() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = [0; 2048];
            let len = socket.read(&mut bytes).await.unwrap();
            socket.write_all(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:1/forbidden\r\nContent-Length: 0\r\n\r\n").await.unwrap();
            String::from_utf8_lossy(&bytes[..len]).to_string()
        });
        let mut provider = crate::provider::tests_for_transport_config();
        provider.outbound_http_user_agent = Some("must-not-override-product".into());
        provider.outbound_http_client = Some(
            crate::providers::test_support::http_builder()
                .no_proxy()
                .user_agent("Product/42")
                .build()
                .unwrap(),
        );
        let client = oauth2_http_client(&provider).unwrap();
        let response = client.get(url).send().await.unwrap();
        assert_eq!(response.status(), 307);
        assert!(server.await.unwrap().contains("Product/42"));
    }

    /// Verify this provider's injection entrypoint retains the product deadline.
    #[tokio::test]
    async fn injected_transport_preserves_product_timeout() {
        let mut provider = crate::provider::tests_for_transport_config();
        provider.outbound_http_client = Some(
            crate::providers::test_support::http_builder()
                .no_proxy()
                .timeout(std::time::Duration::from_millis(50))
                .build()
                .unwrap(),
        );
        let client = oauth2_http_client(&provider).unwrap();
        crate::providers::test_support::assert_injected_timeout(client).await;
    }
}
