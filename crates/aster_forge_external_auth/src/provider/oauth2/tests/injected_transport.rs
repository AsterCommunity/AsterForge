#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::string_slice,
    reason = "test code: a panic fails the test"
)]
use super::*;
const VERIFIER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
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
        VERIFIER,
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
        let mut provider = crate::provider::test_support::tests_for_transport_config();
        provider.token_url = Some(url);
        provider.client_secret = secret.then(|| "request-secret".into());
        provider.outbound_http_client = Some(
            crate::provider::test_support::http_builder()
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
                VERIFIER,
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
        assert_eq!(fields.get("code_verifier").unwrap(), VERIFIER);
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
    let mut provider = crate::provider::test_support::tests_for_transport_config();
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
    let mut provider = crate::provider::test_support::tests_for_transport_config();
    provider.outbound_http_user_agent = Some("must-not-override-product".into());
    provider.outbound_http_client = Some(
        crate::provider::test_support::http_builder()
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
    let mut provider = crate::provider::test_support::tests_for_transport_config();
    provider.outbound_http_client = Some(
        crate::provider::test_support::http_builder()
            .no_proxy()
            .timeout(std::time::Duration::from_millis(50))
            .build()
            .unwrap(),
    );
    let client = oauth2_http_client(&provider).unwrap();
    crate::provider::test_support::assert_injected_timeout(client).await;
}
