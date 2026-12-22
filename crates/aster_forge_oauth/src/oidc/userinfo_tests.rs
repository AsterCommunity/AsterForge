#![expect(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    reason = "test code: a panic fails the test"
)]

use super::token::USERINFO_MAX_BYTES;
use super::*;
use crate::oauth2::ClientAuthenticationMethod;
use aster_forge_crypto::{SignatureAlgorithm, SignaturePublicKey, SignatureTestKey};
use aster_forge_http::HttpClient;
use aster_forge_utils::time::{ManualClock, TimeSource};
use base64::Engine as _;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const NOW: i64 = 1_700_000_000;
const CLIENT_ID: &str = "client-id";
const NONCE: &str = "nonce";
const ACCESS_TOKEN: &str = "access-token-canary";
const SUBJECT: &str = "exact-subject";

#[derive(Clone)]
struct UserInfoReply {
    status: u16,
    content_type: Option<&'static str>,
    body: Vec<u8>,
}

#[derive(Clone, Copy)]
enum UserInfoEndpoint {
    Present,
    Missing,
}

impl UserInfoReply {
    fn json(body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 200,
            content_type: Some("application/json"),
            body: body.into(),
        }
    }

    fn with_content_type(content_type: Option<&'static str>) -> Self {
        Self {
            status: 200,
            content_type,
            body: json!({ "sub": SUBJECT }).to_string().into_bytes(),
        }
    }

    fn status(status: u16) -> Self {
        Self {
            status,
            content_type: Some("application/json"),
            body: json!({ "sub": SUBJECT }).to_string().into_bytes(),
        }
    }
}

struct TestServer {
    issuer: String,
    requests: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Fixture {
    server: TestServer,
    client: OidcClient,
    metadata: ProviderMetadata,
    verified: VerifiedIdToken,
}

fn encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn jwk(key: &SignatureTestKey, kid: &str) -> Value {
    let mut value = match key.public_key() {
        SignaturePublicKey::Rsa { modulus, exponent } => json!({
            "kty": "RSA",
            "kid": kid,
            "use": "sig",
            "alg": key.algorithm().jose_name(),
            "n": encode(modulus),
            "e": encode(exponent),
        }),
        SignaturePublicKey::P256 { x, y } => json!({
            "kty": "EC",
            "crv": "P-256",
            "kid": kid,
            "use": "sig",
            "alg": key.algorithm().jose_name(),
            "x": encode(x),
            "y": encode(y),
        }),
        SignaturePublicKey::P384 { x, y } => json!({
            "kty": "EC",
            "crv": "P-384",
            "kid": kid,
            "use": "sig",
            "alg": key.algorithm().jose_name(),
            "x": encode(x),
            "y": encode(y),
        }),
        SignaturePublicKey::Ed25519(public) => json!({
            "kty": "OKP",
            "crv": "Ed25519",
            "kid": kid,
            "use": "sig",
            "alg": key.algorithm().jose_name(),
            "x": encode(public),
        }),
    };
    value
        .as_object_mut()
        .unwrap()
        .insert("kid".to_owned(), json!(kid));
    value
}

fn signed_token(key: &SignatureTestKey, issuer: &str) -> String {
    let header = json!({
        "alg": key.algorithm().jose_name(),
        "kid": "key",
        "typ": "JWT",
    });
    let claims = json!({
        "iss": issuer,
        "sub": SUBJECT,
        "aud": CLIENT_ID,
        "iat": NOW,
        "exp": NOW + 300,
        "nonce": NONCE,
        "email": "id-token@example.test",
    });
    let message = format!(
        "{}.{}",
        encode(header.to_string().as_bytes()),
        encode(claims.to_string().as_bytes())
    );
    let signature = key.sign(message.as_bytes()).unwrap();
    format!("{message}.{}", encode(&signature))
}

async fn start_server(
    userinfo_endpoint: UserInfoEndpoint,
    jwks: Value,
    reply: UserInfoReply,
) -> TestServer {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let issuer = origin.clone();
    let mut discovery = json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{origin}/authorize"),
        "token_endpoint": format!("{origin}/token"),
        "jwks_uri": format!("{origin}/jwks"),
        "response_types_supported": ["code"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["RS256"],
    });
    if matches!(userinfo_endpoint, UserInfoEndpoint::Present) {
        discovery.as_object_mut().unwrap().insert(
            "userinfo_endpoint".to_owned(),
            json!(format!("{origin}/userinfo")),
        );
    }
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&requests);
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let Ok(read) = stream.read(&mut buffer).await else {
                    break;
                };
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
            }
            let text = String::from_utf8_lossy(&request).into_owned();
            {
                let mut captured = match captured.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                captured.push(text.clone());
            }
            let path = text
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            let (status, content_type, body) = if path == "/.well-known/openid-configuration" {
                (
                    200,
                    Some("application/json"),
                    discovery.to_string().into_bytes(),
                )
            } else if path == "/jwks" {
                (200, Some("application/json"), jwks.to_string().into_bytes())
            } else if path == "/userinfo" {
                (reply.status, reply.content_type, reply.body.clone())
            } else {
                (404, Some("application/json"), b"{}".to_vec())
            };
            let reason = match status {
                200 => "OK",
                201 => "Created",
                403 => "Forbidden",
                _ => "Status",
            };
            let mut response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                body.len()
            )
            .into_bytes();
            if let Some(content_type) = content_type {
                response.extend_from_slice(format!("Content-Type: {content_type}\r\n").as_bytes());
            }
            response.extend_from_slice(b"\r\n");
            response.extend_from_slice(&body);
            drop(stream.write_all(&response).await);
        }
    });
    TestServer {
        issuer,
        requests,
        task,
    }
}

async fn fixture_with(reply: UserInfoReply, userinfo_endpoint: UserInfoEndpoint) -> Fixture {
    let key = SignatureTestKey::generate(SignatureAlgorithm::Rs256).unwrap();
    let jwks = json!({ "keys": [jwk(&key, "key")] });
    let server = start_server(userinfo_endpoint, jwks, reply).await;
    let http = HttpClient::builder().no_proxy().build().unwrap();
    let clock = ManualClock::new(chrono::DateTime::from_timestamp(NOW, 0).unwrap());
    let source: Arc<dyn TimeSource> = Arc::new(clock);
    let runtime = Arc::new(OidcRuntime::new(source));
    let client = OidcClient::exact(
        OidcClientSettings {
            issuer: server.issuer.clone(),
            client_id: CLIENT_ID.to_owned(),
            client_secret: None,
            authentication_method: ClientAuthenticationMethod::PublicClient,
            scopes: "openid profile email".to_owned(),
        },
        http,
        runtime,
    )
    .unwrap();
    let metadata = client.discover().await.unwrap();
    let token = signed_token(&key, &server.issuer);
    let verified = client
        .validate_id_token(&metadata, &token, ACCESS_TOKEN, NONCE)
        .await
        .unwrap();
    Fixture {
        server,
        client,
        metadata,
        verified,
    }
}

async fn fetch_body(reply: UserInfoReply) -> Result<VerifiedUserInfo, OidcError> {
    let fixture = fixture_with(reply, UserInfoEndpoint::Present).await;
    fixture
        .client
        .fetch_userinfo(&fixture.metadata, &fixture.verified, ACCESS_TOKEN)
        .await
}

#[tokio::test]
async fn userinfo_returns_only_validated_claims_without_replacing_id_token_identity() {
    let fixture = fixture_with(
        UserInfoReply {
            status: 200,
            content_type: Some("Application/JSON; charset=utf-8"),
            body: json!({
                "sub": SUBJECT,
                "email": "userinfo@example.test",
                "email_verified": true,
                "name": "User Info Name",
                "preferred_username": "userinfo-name",
                "unused": { "nested": true },
            })
            .to_string()
            .into_bytes(),
        },
        UserInfoEndpoint::Present,
    )
    .await;
    let userinfo = fixture
        .client
        .fetch_userinfo(&fixture.metadata, &fixture.verified, ACCESS_TOKEN)
        .await
        .unwrap();
    assert_eq!(userinfo.subject(), SUBJECT);
    assert_eq!(userinfo.email(), Some("userinfo@example.test"));
    assert_eq!(userinfo.email_verified(), Some(true));
    assert_eq!(userinfo.name(), Some("User Info Name"));
    assert_eq!(userinfo.preferred_username(), Some("userinfo-name"));
    assert_eq!(fixture.verified.subject(), SUBJECT);
    assert_eq!(fixture.verified.email(), Some("id-token@example.test"));
    let debug = format!("{userinfo:?}");
    assert_eq!(debug, "VerifiedUserInfo(<validated>)");
    assert!(!debug.contains("userinfo@example.test"));

    let requests = match fixture.server.requests.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let userinfo_request = requests
        .iter()
        .find(|request| request.starts_with("GET /userinfo "))
        .unwrap();
    let lower = userinfo_request.to_ascii_lowercase();
    assert!(lower.contains("authorization: bearer access-token-canary\r\n"));
    assert!(lower.contains("accept: application/json\r\n"));
}

#[tokio::test]
async fn userinfo_subject_must_be_valid_and_exactly_match_the_verified_subject() {
    let cases = [
        (
            json!({ "sub": "different-subject" }),
            OidcError::UserInfoSubjectMismatch,
        ),
        (json!({}), OidcError::InvalidUserInfoSubject),
        (json!({ "sub": 42 }), OidcError::InvalidUserInfoSubject),
        (json!({ "sub": "" }), OidcError::InvalidUserInfoSubject),
        (
            json!({ "sub": "x".repeat(256) }),
            OidcError::InvalidUserInfoSubject,
        ),
        (
            json!({ "sub": format!("{SUBJECT}\n") }),
            OidcError::InvalidUserInfoSubject,
        ),
    ];
    for (claims, expected) in cases {
        let result = fetch_body(UserInfoReply::json(claims.to_string().into_bytes())).await;
        assert_eq!(result.unwrap_err(), expected);
    }
}

#[tokio::test]
async fn userinfo_rejects_invalid_duplicate_and_excessively_nested_json() {
    let mut deep = br#"{"sub":"exact-subject","extra":"#.to_vec();
    deep.extend(std::iter::repeat_n(b'[', 40));
    deep.push(b'0');
    deep.extend(std::iter::repeat_n(b']', 40));
    deep.push(b'}');
    let cases = [
        b"not-json".to_vec(),
        br#"{"sub":"exact-subject","sub":"exact-subject"}"#.to_vec(),
        deep,
    ];
    for body in cases {
        let result = fetch_body(UserInfoReply::json(body)).await;
        assert_eq!(result.unwrap_err(), OidcError::InvalidUserInfo);
    }
}

#[tokio::test]
async fn userinfo_optional_claims_have_strict_types_and_bounds() {
    let cases = [
        (
            json!({ "sub": SUBJECT, "email": 42 }),
            OidcError::InvalidUserInfoClaim("email"),
        ),
        (
            json!({ "sub": SUBJECT, "email_verified": "true" }),
            OidcError::InvalidUserInfoClaim("email_verified"),
        ),
        (
            json!({ "sub": SUBJECT, "name": "x".repeat(1025) }),
            OidcError::InvalidUserInfoClaim("name"),
        ),
        (
            json!({ "sub": SUBJECT, "preferred_username": "bad\nvalue" }),
            OidcError::InvalidUserInfoClaim("preferred_username"),
        ),
    ];
    for (claims, expected) in cases {
        let result = fetch_body(UserInfoReply::json(claims.to_string().into_bytes())).await;
        assert_eq!(result.unwrap_err(), expected);
    }

    let minimal = fetch_body(UserInfoReply::json(
        json!({ "sub": SUBJECT }).to_string().into_bytes(),
    ))
    .await
    .unwrap();
    assert_eq!(minimal.email(), None);
    assert_eq!(minimal.email_verified(), None);
    assert_eq!(minimal.name(), None);
    assert_eq!(minimal.preferred_username(), None);
}

#[tokio::test]
async fn userinfo_requires_http_200_and_an_application_json_media_type() {
    assert_eq!(
        fetch_body(UserInfoReply::status(201)).await.unwrap_err(),
        OidcError::UserInfoStatus(201)
    );
    assert_eq!(
        fetch_body(UserInfoReply::status(403)).await.unwrap_err(),
        OidcError::UserInfoStatus(403)
    );
    assert_eq!(
        fetch_body(UserInfoReply::with_content_type(Some("text/plain")))
            .await
            .unwrap_err(),
        OidcError::InvalidUserInfo
    );
    assert_eq!(
        fetch_body(UserInfoReply::with_content_type(None))
            .await
            .unwrap_err(),
        OidcError::InvalidUserInfo
    );
}

#[tokio::test]
async fn userinfo_rejects_a_body_over_the_protocol_bound() {
    let body = vec![b'x'; USERINFO_MAX_BYTES + 1];
    let result = fetch_body(UserInfoReply::json(body)).await;
    assert_eq!(result.unwrap_err(), OidcError::UserInfoTooLarge);
}

#[tokio::test]
async fn userinfo_requires_a_bound_metadata_document_with_the_endpoint() {
    let fixture = fixture_with(UserInfoReply::status(200), UserInfoEndpoint::Missing).await;
    let result = fixture
        .client
        .fetch_userinfo(&fixture.metadata, &fixture.verified, ACCESS_TOKEN)
        .await;
    assert_eq!(result.unwrap_err(), OidcError::MissingUserInfoEndpoint);

    let other = OidcClient::exact(
        OidcClientSettings {
            issuer: "https://other.example".to_owned(),
            client_id: CLIENT_ID.to_owned(),
            client_secret: None,
            authentication_method: ClientAuthenticationMethod::PublicClient,
            scopes: "openid".to_owned(),
        },
        HttpClient::builder().no_proxy().build().unwrap(),
        Arc::new(OidcRuntime::new(Arc::new(ManualClock::new(
            chrono::DateTime::from_timestamp(NOW, 0).unwrap(),
        )))),
    )
    .unwrap();
    let result = other
        .fetch_userinfo(&fixture.metadata, &fixture.verified, ACCESS_TOKEN)
        .await;
    assert_eq!(result.unwrap_err(), OidcError::DiscoveryIssuerMismatch);
}
