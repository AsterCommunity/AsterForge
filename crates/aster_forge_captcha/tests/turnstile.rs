//! Turnstile siteverify over a pinned local TLS server: accepted, rejected, error statuses,
//! malformed and oversized replies, transport failure, request form fields and redaction.
#![cfg(feature = "turnstile")]
#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::unwrap_used,
    reason = "test code: a panic fails the test"
)]

use std::sync::Arc;

use aster_forge_captcha::providers::turnstile::{TurnstileConfig, TurnstileProvider};
use aster_forge_captcha::{CaptchaFieldProblem, CaptchaProviderError, TokenVerifier, Verdict};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::rustls::{
    ServerConfig,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer},
};

const SITEVERIFY_HOST: &str = "challenges.cloudflare.com";

/// A pinned TLS mock of the siteverify endpoint: answers one request with `response`, and
/// returns the client that trusts and reaches it plus the request head the server saw.
async fn mock_siteverify(
    response: &'static [u8],
) -> (
    aster_forge_http::HttpClient,
    Arc<tokio::sync::Mutex<String>>,
) {
    let cert = rcgen::generate_simple_self_signed(vec![SITEVERIFY_HOST.into()]).unwrap();
    let root = reqwest::Certificate::from_der(cert.cert.der()).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let provider = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider();
    let config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert.cert.der().to_vec())],
            PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into(),
        )
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let seen = Arc::new(tokio::sync::Mutex::new(String::new()));
    let seen_clone = Arc::clone(&seen);
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut tls = acceptor.accept(socket).await.unwrap();
        // Read until the headers end, then the whole body by its declared length: a single
        // read may return only part of the request.
        let mut buf = Vec::new();
        let header_end = loop {
            let mut chunk = [0u8; 1024];
            let n = tls.read(&mut chunk).await.unwrap();
            assert!(n > 0, "connection closed before the request headers ended");
            buf.extend_from_slice(chunk.get(..n).unwrap_or(&chunk));
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            assert!(buf.len() < 16 * 1024, "request headers too long");
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
        let content_length: usize = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(0);
        while buf.len() < header_end + content_length {
            let mut chunk = [0u8; 1024];
            let n = tls.read(&mut chunk).await.unwrap();
            assert!(n > 0, "connection closed before the request body ended");
            buf.extend_from_slice(chunk.get(..n).unwrap_or(&chunk));
            assert!(buf.len() < 64 * 1024, "request body too long");
        }
        *seen_clone.lock().await =
            String::from_utf8_lossy(&buf[..header_end + content_length]).into_owned();
        tls.write_all(response).await.unwrap();
        tls.shutdown().await.unwrap();
    });
    let client = aster_forge_http::HttpClient::builder()
        .add_root_certificate(root)
        .resolve_to_addrs(SITEVERIFY_HOST, &[addr])
        .build()
        .unwrap();
    (client, seen)
}

fn provider(client: aster_forge_http::HttpClient) -> TurnstileProvider {
    TurnstileProvider::new(TurnstileConfig {
        site_key: "site-key".into(),
        secret_key: "secret-key".into(),
        http_client: Some(client),
    })
    .unwrap()
}

fn ok_response(body: &'static str) -> &'static [u8] {
    Box::leak(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_boxed_str(),
    )
    .as_bytes()
}

#[tokio::test]
async fn an_accepted_token_sends_secret_response_and_remoteip() {
    let (client, seen) = mock_siteverify(ok_response(r#"{"success":true}"#)).await;
    let proxies = aster_forge_utils::net::TrustedProxies::parse::<&str>(&[]).unwrap();
    let source = proxies.client_address("198.51.100.7".parse().unwrap(), []);
    let verdict = provider(client)
        .verify("tok-123", Some(source))
        .await
        .unwrap();
    assert_eq!(verdict, Verdict::Accepted);
    let request = seen.lock().await.clone();
    assert!(
        request.starts_with("POST /turnstile/v0/siteverify HTTP/1.1"),
        "{request}"
    );
    assert!(request.contains("secret=secret-key"), "{request}");
    assert!(request.contains("response=tok-123"), "{request}");
    assert!(request.contains("remoteip=198.51.100.7"), "{request}");
}

#[tokio::test]
async fn a_rejected_token_answers_rejected_and_omits_remoteip_without_source() {
    let (client, seen) = mock_siteverify(ok_response(
        r#"{"success":false,"error-codes":["invalid-input-response"]}"#,
    ))
    .await;
    let verdict = provider(client).verify("bad", None).await.unwrap();
    assert_eq!(verdict, Verdict::Rejected);
    let request = seen.lock().await.clone();
    assert!(!request.contains("remoteip="), "{request}");
}

#[tokio::test]
async fn a_non_success_status_is_an_http_status_error() {
    let (client, _) = mock_siteverify(
        b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await;
    let err = provider(client).verify("tok", None).await.unwrap_err();
    assert!(
        matches!(err, CaptchaProviderError::HttpStatus { status: 502 }),
        "{err:?}"
    );
    assert_eq!(err.to_string(), "the captcha provider answered HTTP 502");
}

#[tokio::test]
async fn a_malformed_reply_is_an_invalid_response() {
    let (client, _) = mock_siteverify(ok_response("not json")).await;
    let err = provider(client).verify("tok", None).await.unwrap_err();
    assert!(
        matches!(err, CaptchaProviderError::InvalidResponse),
        "{err:?}"
    );
}

#[tokio::test]
async fn an_oversized_reply_is_refused_by_the_bound() {
    let body = format!("{{\"success\":true,\"pad\":\"{}\"}}", "x".repeat(70 * 1024));
    let body: &'static str = Box::leak(body.into_boxed_str());
    let (client, _) = mock_siteverify(ok_response(body)).await;
    let err = provider(client).verify("tok", None).await.unwrap_err();
    assert!(
        matches!(err, CaptchaProviderError::ResponseTooLarge { .. }),
        "{err:?}"
    );
}

#[tokio::test]
async fn an_unreachable_endpoint_is_a_transport_error() {
    let cert = rcgen::generate_simple_self_signed(vec![SITEVERIFY_HOST.into()]).unwrap();
    let root = reqwest::Certificate::from_der(cert.cert.der()).unwrap();
    // Port 1 is never listening: the pinned connection fails.
    let client = aster_forge_http::HttpClient::builder()
        .add_root_certificate(root)
        .resolve_to_addrs(SITEVERIFY_HOST, &["127.0.0.1:1".parse().unwrap()])
        .build()
        .unwrap();
    let err = provider(client).verify("tok", None).await.unwrap_err();
    assert!(matches!(err, CaptchaProviderError::Transport(_)), "{err:?}");
    assert_eq!(err.kind_str(), "transport");
}

#[tokio::test]
async fn a_provider_internal_error_is_a_provider_failure_not_a_rejected_token() {
    let (client, _) = mock_siteverify(ok_response(
        r#"{"success":false,"error-codes":["internal-error"]}"#,
    ))
    .await;
    let err = provider(client).verify("tok", None).await.unwrap_err();
    assert!(
        matches!(
            err,
            CaptchaProviderError::ProviderRefused {
                reason: aster_forge_captcha::CaptchaRefusalReason::InternalError
            }
        ),
        "{err:?}"
    );
    assert_eq!(err.kind_str(), "provider_refused");
}

#[tokio::test]
async fn an_invalid_secret_is_a_provider_failure_not_a_rejected_token() {
    let (client, _) = mock_siteverify(ok_response(
        r#"{"success":false,"error-codes":["invalid-input-secret"]}"#,
    ))
    .await;
    let err = provider(client).verify("tok", None).await.unwrap_err();
    assert!(
        matches!(
            err,
            CaptchaProviderError::ProviderRefused {
                reason: aster_forge_captcha::CaptchaRefusalReason::InvalidSecret
            }
        ),
        "{err:?}"
    );
}

#[test]
fn configuration_validation_refuses_blank_and_whitespace_keys() {
    let config = |site_key: &str, secret_key: &str| TurnstileConfig {
        site_key: site_key.to_owned(),
        secret_key: secret_key.to_owned(),
        http_client: None,
    };
    let err = TurnstileProvider::new(config(" ", "secret")).err().unwrap();
    assert!(matches!(
        err,
        CaptchaProviderError::InvalidInput {
            field: "site_key",
            problem: CaptchaFieldProblem::Empty
        }
    ));
    let err = TurnstileProvider::new(config("site", "sec ret"))
        .err()
        .unwrap();
    assert!(matches!(
        err,
        CaptchaProviderError::InvalidInput {
            field: "secret_key",
            problem: CaptchaFieldProblem::ContainsWhitespace
        }
    ));
    // Surrounding whitespace is refused too, not trimmed away silently.
    let err = TurnstileProvider::new(config(" site", "secret"))
        .err()
        .unwrap();
    assert!(matches!(
        err,
        CaptchaProviderError::InvalidInput {
            field: "site_key",
            problem: CaptchaFieldProblem::ContainsWhitespace
        }
    ));
    let err = TurnstileProvider::new(config("site", "secret "))
        .err()
        .unwrap();
    assert!(matches!(
        err,
        CaptchaProviderError::InvalidInput {
            field: "secret_key",
            problem: CaptchaFieldProblem::ContainsWhitespace
        }
    ));
}

#[test]
fn the_config_and_provider_debug_hide_the_secret() {
    let config = TurnstileConfig {
        site_key: "site".into(),
        secret_key: "super-secret".into(),
        http_client: None,
    };
    let debug = format!("{config:?}");
    assert!(!debug.contains("super-secret"), "{debug}");
    let provider = TurnstileProvider::new(config).unwrap();
    let debug = format!("{provider:?}");
    assert!(!debug.contains("super-secret"), "{debug}");
    assert_eq!(provider.kind(), aster_forge_captcha::CaptchaKind::Turnstile);
    assert_eq!(provider.site_key(), "site");
}
