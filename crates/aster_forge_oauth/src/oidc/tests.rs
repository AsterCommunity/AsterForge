#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

use super::client::OidcClientSettings;
use super::*;
use crate::oauth2::ClientAuthenticationMethod;
use aster_forge_crypto::{
    Sha256Hasher, Sha384Hasher, SignatureAlgorithm, SignaturePublicKey, SignatureTestKey,
};
use aster_forge_http::HttpClient;
use aster_forge_utils::time::{ManualClock, TimeSource};
use base64::Engine as _;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const NOW: i64 = 1_700_000_000;
const ISSUER_PATH: &str = "";
const NONCE: &str = "nonce";
const CLIENT_ID: &str = "client-id";

struct ProviderServer {
    issuer: String,
    task: tokio::task::JoinHandle<()>,
    jwks_requests: Arc<AtomicUsize>,
}

impl Drop for ProviderServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Fixture {
    server: ProviderServer,
    client: OidcClient,
    metadata: ProviderMetadata,
    clock: ManualClock,
}

#[derive(Clone, Copy)]
struct ServerPolicy {
    jwks_delay: Duration,
    cache_control: Option<&'static str>,
}

fn encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn jwk(key: &SignatureTestKey, kid: &str) -> Value {
    let mut value = match key.public_key() {
        SignaturePublicKey::Rsa { modulus, exponent } => json!({
            "kty": "RSA", "kid": kid, "use": "sig", "n": encode(modulus), "e": encode(exponent)
        }),
        SignaturePublicKey::P256 { x, y } => json!({
            "kty": "EC", "crv": "P-256", "kid": kid, "use": "sig",
            "x": encode(x), "y": encode(y)
        }),
        SignaturePublicKey::P384 { x, y } => json!({
            "kty": "EC", "crv": "P-384", "kid": kid, "use": "sig",
            "x": encode(x), "y": encode(y)
        }),
        SignaturePublicKey::Ed25519(public) => json!({
            "kty": "OKP", "crv": "Ed25519", "kid": kid, "use": "sig", "x": encode(public)
        }),
    };
    value
        .as_object_mut()
        .unwrap()
        .insert("alg".to_owned(), json!(key.algorithm().jose_name()));
    value
}

fn jwks(keys: &[Value]) -> Value {
    json!({ "keys": keys })
}

fn signed_with_header(key: &SignatureTestKey, header: &Value, claims: &Value) -> String {
    let message = format!(
        "{}.{}",
        encode(header.to_string().as_bytes()),
        encode(claims.to_string().as_bytes())
    );
    let signature = key.sign(message.as_bytes()).unwrap();
    format!("{message}.{}", encode(&signature))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "test call sites construct JSON claims inline; the helper only serializes them"
)]
fn token(key: &SignatureTestKey, kid: &str, claims: Value) -> String {
    signed_with_header(
        key,
        &json!({ "alg": key.algorithm().jose_name(), "kid": kid, "typ": "JWT" }),
        &claims,
    )
}

fn base_claims(issuer: &str, now: i64) -> Value {
    json!({
        "iss": issuer,
        "sub": "exact-subject",
        "aud": CLIENT_ID,
        "iat": now,
        "exp": now + 300,
        "nonce": NONCE,
        "email": "alice@example.com",
        "email_verified": true,
        "name": "Alice Example",
        "preferred_username": "alice",
    })
}

async fn start_server(jwks_versions: Vec<Value>) -> ProviderServer {
    start_server_with(
        jwks_versions,
        ServerPolicy {
            jwks_delay: Duration::ZERO,
            cache_control: None,
        },
    )
    .await
}

async fn start_server_with(jwks_versions: Vec<Value>, policy: ServerPolicy) -> ProviderServer {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let issuer = format!("{origin}{ISSUER_PATH}");
    let mut supported = Vec::new();
    for version in &jwks_versions {
        for key in version["keys"].as_array().into_iter().flatten() {
            if let Some(algorithm) = key["alg"].as_str()
                && !supported.iter().any(|existing| existing == algorithm)
            {
                supported.push(algorithm.to_owned());
            }
        }
    }
    let versions = Arc::new(Mutex::new(VecDeque::from(jwks_versions)));
    let discovery = json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{origin}/authorize"),
        "token_endpoint": format!("{origin}/token"),
        "userinfo_endpoint": format!("{origin}/userinfo"),
        "jwks_uri": format!("{origin}/jwks"),
        "response_types_supported": ["code"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": supported,
    });
    let jwks_requests = Arc::new(AtomicUsize::new(0));
    let jwks_counter = Arc::clone(&jwks_requests);
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let discovery = discovery.clone();
            let versions = Arc::clone(&versions);
            let jwks_counter = Arc::clone(&jwks_counter);
            tokio::spawn(async move {
                serve_connection(stream, discovery, versions, jwks_counter, policy).await;
            });
        }
    });
    ProviderServer {
        issuer,
        task,
        jwks_requests,
    }
}

async fn serve_connection(
    mut stream: TcpStream,
    discovery: Value,
    versions: Arc<Mutex<VecDeque<Value>>>,
    jwks_requests: Arc<AtomicUsize>,
    policy: ServerPolicy,
) {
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
    let first = String::from_utf8_lossy(&request)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned();
    let path = first.split_whitespace().nth(1).unwrap_or("/");
    let (body, cache_control) = if path == "/.well-known/openid-configuration" {
        (discovery.to_string(), None)
    } else if path == "/jwks" {
        jwks_requests.fetch_add(1, Ordering::SeqCst);
        if !policy.jwks_delay.is_zero() {
            tokio::time::sleep(policy.jwks_delay).await;
        }
        let mut versions = match versions.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let body = if versions.len() > 1 {
            versions.pop_front().unwrap_or(Value::Null)
        } else {
            versions.front().cloned().unwrap_or_else(|| jwks(&[]))
        }
        .to_string();
        (body, policy.cache_control)
    } else {
        (String::new(), None)
    };
    let cache_control = cache_control
        .map(|value| format!("Cache-Control: {value}\r\n"))
        .unwrap_or_default();
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{cache_control}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    drop(stream.write_all(response.as_bytes()).await);
}

async fn fixture_with(_algorithm: SignatureAlgorithm, versions: Vec<Value>, now: i64) -> Fixture {
    let server = start_server(versions).await;
    let http = HttpClient::builder().no_proxy().build().unwrap();
    let clock = ManualClock::new(chrono::DateTime::from_timestamp(now, 0).unwrap());
    let source: Arc<dyn TimeSource> = Arc::new(clock.clone());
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
    Fixture {
        server,
        client,
        metadata,
        clock,
    }
}

async fn validated(
    fixture: &Fixture,
    token: &str,
    access_token: &str,
    nonce: &str,
) -> Result<VerifiedIdToken, OidcError> {
    fixture
        .client
        .validate_id_token(&fixture.metadata, token, access_token, nonce)
        .await
}

#[tokio::test]
async fn a_valid_signed_token_is_the_only_source_of_profile_claims() {
    let key = SignatureTestKey::generate(SignatureAlgorithm::Rs256).unwrap();
    let server = start_server(vec![jwks(&[jwk(&key, "key")])]).await;
    let http = HttpClient::builder().no_proxy().build().unwrap();
    let clock = ManualClock::new(chrono::DateTime::from_timestamp(NOW, 0).unwrap());
    let source: Arc<dyn TimeSource> = Arc::new(clock.clone());
    let client = OidcClient::exact(
        OidcClientSettings {
            issuer: server.issuer.clone(),
            client_id: CLIENT_ID.to_owned(),
            client_secret: None,
            authentication_method: ClientAuthenticationMethod::PublicClient,
            scopes: "openid profile email".to_owned(),
        },
        http,
        Arc::new(OidcRuntime::new(source)),
    )
    .unwrap();
    let metadata = client.discover().await.unwrap();
    let mut claims = base_claims(&server.issuer, NOW);
    let access_token = "access-token";
    let mut hasher = Sha256Hasher::new();
    hasher.update(access_token.as_bytes());
    let digest = hasher.finalize();
    claims
        .as_object_mut()
        .unwrap()
        .insert("at_hash".to_owned(), json!(encode(&digest[..16])));
    let compact = token(&key, "key", claims);
    let verified = client
        .validate_id_token(&metadata, &compact, access_token, NONCE)
        .await
        .unwrap();
    assert_eq!(verified.issuer(), server.issuer);
    assert_eq!(verified.subject(), "exact-subject");
    assert_eq!(verified.email(), Some("alice@example.com"));
    assert_eq!(verified.email_verified(), Some(true));
    assert_eq!(verified.name(), Some("Alice Example"));
    assert_eq!(verified.preferred_username(), Some("alice"));
    assert_eq!(format!("{verified:?}"), "VerifiedIdToken(<validated>)");

    let (message, signature) = compact.rsplit_once('.').unwrap();
    let mut signature = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(signature)
        .unwrap();
    signature[0] ^= 1;
    let changed = format!("{message}.{}", encode(&signature));
    assert_eq!(
        client
            .validate_id_token(&metadata, &changed, access_token, NONCE)
            .await
            .unwrap_err(),
        OidcError::InvalidSignature
    );
}

#[tokio::test]
async fn a_rotated_key_is_refreshed_once_and_then_refresh_is_cooldown_limited() {
    let old = SignatureTestKey::generate(SignatureAlgorithm::Es256).unwrap();
    let new = SignatureTestKey::generate(SignatureAlgorithm::Es256).unwrap();
    let fixture = fixture_with(
        SignatureAlgorithm::Es256,
        vec![jwks(&[jwk(&old, "old")]), jwks(&[jwk(&new, "new")])],
        NOW,
    )
    .await;
    let old_count = fixture
        .client
        .jwks_key_count(&fixture.metadata)
        .await
        .unwrap();
    assert_eq!(old_count, 1);
    let compact = token(&new, "new", base_claims(&fixture.server.issuer, NOW));
    validated(&fixture, &compact, "access", NONCE)
        .await
        .unwrap();

    let unknown = token(&new, "unknown", base_claims(&fixture.server.issuer, NOW));
    assert_eq!(
        validated(&fixture, &unknown, "access", NONCE)
            .await
            .unwrap_err(),
        OidcError::JwksRefreshThrottled
    );
}

#[tokio::test]
async fn a_refresh_that_still_lacks_the_key_fails_closed() {
    let old = SignatureTestKey::generate(SignatureAlgorithm::Rs256).unwrap();
    let new = SignatureTestKey::generate(SignatureAlgorithm::Rs256).unwrap();
    let fixture = fixture_with(
        SignatureAlgorithm::Rs256,
        vec![jwks(&[jwk(&old, "old")]), jwks(&[jwk(&old, "old")])],
        NOW,
    )
    .await;
    fixture
        .client
        .jwks_key_count(&fixture.metadata)
        .await
        .unwrap();
    let compact = token(&new, "missing", base_claims(&fixture.server.issuer, NOW));
    assert_eq!(
        validated(&fixture, &compact, "access", NONCE)
            .await
            .unwrap_err(),
        OidcError::JwksKeyNotFound
    );
}

#[tokio::test]
async fn jwks_cache_is_scoped_by_client_id() {
    let key = SignatureTestKey::generate(SignatureAlgorithm::Es256).unwrap();
    let server = start_server(vec![jwks(&[jwk(&key, "key")])]).await;
    let http = HttpClient::builder().no_proxy().build().unwrap();
    let clock = ManualClock::new(chrono::DateTime::from_timestamp(NOW, 0).unwrap());
    let runtime = Arc::new(OidcRuntime::new(Arc::new(clock)));
    let client = |client_id: &str| {
        OidcClient::exact(
            OidcClientSettings {
                issuer: server.issuer.clone(),
                client_id: client_id.to_owned(),
                client_secret: None,
                authentication_method: ClientAuthenticationMethod::PublicClient,
                scopes: "openid".to_owned(),
            },
            http.clone(),
            Arc::clone(&runtime),
        )
        .unwrap()
    };
    let first = client("client-a");
    let second = client("client-b");
    let first_metadata = first.discover().await.unwrap();
    let second_metadata = second.discover().await.unwrap();

    assert_eq!(first.jwks_key_count(&first_metadata).await.unwrap(), 1);
    assert_eq!(second.jwks_key_count(&second_metadata).await.unwrap(), 1);
    assert_eq!(server.jwks_requests.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn concurrent_jwks_reads_share_one_fetch() {
    let key = SignatureTestKey::generate(SignatureAlgorithm::Es256).unwrap();
    let server = start_server_with(
        vec![jwks(&[jwk(&key, "key")])],
        ServerPolicy {
            jwks_delay: Duration::from_millis(100),
            cache_control: Some("max-age=60"),
        },
    )
    .await;
    let http = HttpClient::builder().no_proxy().build().unwrap();
    let clock = ManualClock::new(chrono::DateTime::from_timestamp(NOW, 0).unwrap());
    let runtime = Arc::new(OidcRuntime::new(Arc::new(clock)));
    let client = OidcClient::exact(
        OidcClientSettings {
            issuer: server.issuer.clone(),
            client_id: CLIENT_ID.to_owned(),
            client_secret: None,
            authentication_method: ClientAuthenticationMethod::PublicClient,
            scopes: "openid".to_owned(),
        },
        http,
        runtime,
    )
    .unwrap();
    let metadata = client.discover().await.unwrap();

    let (first, second) = tokio::join!(
        client.jwks_key_count(&metadata),
        client.jwks_key_count(&metadata)
    );
    assert_eq!(first.unwrap(), 1);
    assert_eq!(second.unwrap(), 1);
    assert_eq!(server.jwks_requests.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cancelled_jwks_fetch_does_not_poison_the_next_request() {
    let key = SignatureTestKey::generate(SignatureAlgorithm::Es256).unwrap();
    let server = start_server_with(
        vec![jwks(&[jwk(&key, "key")])],
        ServerPolicy {
            jwks_delay: Duration::from_millis(150),
            cache_control: None,
        },
    )
    .await;
    let http = HttpClient::builder().no_proxy().build().unwrap();
    let clock = ManualClock::new(chrono::DateTime::from_timestamp(NOW, 0).unwrap());
    let runtime = Arc::new(OidcRuntime::new(Arc::new(clock)));
    let client = Arc::new(
        OidcClient::exact(
            OidcClientSettings {
                issuer: server.issuer.clone(),
                client_id: CLIENT_ID.to_owned(),
                client_secret: None,
                authentication_method: ClientAuthenticationMethod::PublicClient,
                scopes: "openid".to_owned(),
            },
            http,
            runtime,
        )
        .unwrap(),
    );
    let metadata = client.discover().await.unwrap();
    let first_client = Arc::clone(&client);
    let first_metadata = metadata.clone();
    let first = tokio::spawn(async move { first_client.jwks_key_count(&first_metadata).await });
    for _ in 0..100 {
        if server.jwks_requests.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(server.jwks_requests.load(Ordering::SeqCst), 1);
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());

    assert_eq!(client.jwks_key_count(&metadata).await.unwrap(), 1);
    assert_eq!(server.jwks_requests.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn cache_control_controls_jwks_reuse() {
    for (cache_control, expected_requests) in [("max-age=60", 1), ("no-store", 2)] {
        let key = SignatureTestKey::generate(SignatureAlgorithm::Es256).unwrap();
        let server = start_server_with(
            vec![jwks(&[jwk(&key, "key")])],
            ServerPolicy {
                jwks_delay: Duration::ZERO,
                cache_control: Some(cache_control),
            },
        )
        .await;
        let http = HttpClient::builder().no_proxy().build().unwrap();
        let clock = ManualClock::new(chrono::DateTime::from_timestamp(NOW, 0).unwrap());
        let runtime = Arc::new(OidcRuntime::new(Arc::new(clock)));
        let client = OidcClient::exact(
            OidcClientSettings {
                issuer: server.issuer.clone(),
                client_id: CLIENT_ID.to_owned(),
                client_secret: None,
                authentication_method: ClientAuthenticationMethod::PublicClient,
                scopes: "openid".to_owned(),
            },
            http,
            runtime,
        )
        .unwrap();
        let metadata = client.discover().await.unwrap();
        assert_eq!(client.jwks_key_count(&metadata).await.unwrap(), 1);
        assert_eq!(client.jwks_key_count(&metadata).await.unwrap(), 1);
        assert_eq!(
            server.jwks_requests.load(Ordering::SeqCst),
            expected_requests,
            "{cache_control}"
        );
    }
}

#[tokio::test]
async fn jwks_selection_is_strict_about_kid_use_ops_alg_and_uniqueness() {
    let first = SignatureTestKey::generate(SignatureAlgorithm::Rs256).unwrap();
    let second = SignatureTestKey::generate(SignatureAlgorithm::Rs256).unwrap();
    let fixture = fixture_with(
        SignatureAlgorithm::Rs256,
        vec![jwks(&[jwk(&first, "one"), jwk(&second, "two")])],
        NOW,
    )
    .await;
    let issuer = &fixture.server.issuer;
    let unique = token(&second, "two", base_claims(issuer, NOW));
    validated(&fixture, &unique, "access", NONCE).await.unwrap();

    let no_kid = signed_with_header(
        &first,
        &json!({ "alg": "RS256", "typ": "JWT" }),
        &base_claims(issuer, NOW),
    );
    assert_eq!(
        validated(&fixture, &no_kid, "access", NONCE)
            .await
            .unwrap_err(),
        OidcError::JwksAmbiguousKey
    );

    let mut wrong_alg = jwk(&first, "rs");
    wrong_alg
        .as_object_mut()
        .unwrap()
        .insert("alg".to_owned(), json!("PS256"));
    let alg_fixture = fixture_with(
        SignatureAlgorithm::Rs256,
        vec![jwks(&[wrong_alg, jwk(&first, "another")])],
        NOW,
    )
    .await;
    let signed = token(&first, "rs", base_claims(&alg_fixture.server.issuer, NOW));
    assert_eq!(
        validated(&alg_fixture, &signed, "access", NONCE)
            .await
            .unwrap_err(),
        OidcError::JwksKeyNotFound
    );

    for (field, value) in [("use", json!("enc")), ("key_ops", json!(["sign"]))] {
        let mut excluded = jwk(&first, "excluded");
        excluded
            .as_object_mut()
            .unwrap()
            .insert(field.to_owned(), value);
        let excluded_fixture =
            fixture_with(SignatureAlgorithm::Rs256, vec![jwks(&[excluded])], NOW).await;
        let signed = token(
            &first,
            "excluded",
            base_claims(&excluded_fixture.server.issuer, NOW),
        );
        assert_eq!(
            validated(&excluded_fixture, &signed, "access", NONCE)
                .await
                .unwrap_err(),
            OidcError::JwksKeyNotFound,
            "{field}"
        );
    }

    let rs_fixture = fixture_with(
        SignatureAlgorithm::Rs256,
        vec![jwks(&[jwk(&first, "rs-only")])],
        NOW,
    )
    .await;
    let ec = SignatureTestKey::generate(SignatureAlgorithm::Es256).unwrap();
    let unadvertised = token(&ec, "ec", base_claims(&rs_fixture.server.issuer, NOW));
    assert_eq!(
        validated(&rs_fixture, &unadvertised, "access", NONCE)
            .await
            .unwrap_err(),
        OidcError::AlgorithmNotAllowed
    );
}

#[tokio::test]
async fn issuer_audience_azp_and_nonce_each_have_an_independent_rejection() {
    let key = SignatureTestKey::generate(SignatureAlgorithm::Ps256).unwrap();
    let fixture = fixture_with(
        SignatureAlgorithm::Ps256,
        vec![jwks(&[jwk(&key, "key")])],
        NOW,
    )
    .await;
    let issuer = fixture.server.issuer.clone();
    let mut wrong_issuer = base_claims(&issuer, NOW);
    wrong_issuer["iss"] = json!(format!("{issuer}/"));
    let mut wrong_audience = base_claims(&issuer, NOW);
    wrong_audience["aud"] = json!("another-client");
    let mut missing_azp = base_claims(&issuer, NOW);
    missing_azp["aud"] = json!([CLIENT_ID, "another-client"]);
    let mut wrong_azp = base_claims(&issuer, NOW);
    wrong_azp["azp"] = json!("another-client");
    for (claims, expected) in [
        (wrong_issuer, OidcError::IssuerMismatch),
        (wrong_audience, OidcError::AudienceMismatch),
        (missing_azp, OidcError::AuthorizedPartyMismatch),
        (wrong_azp, OidcError::AuthorizedPartyMismatch),
    ] {
        let compact = token(&key, "key", claims);
        assert_eq!(
            validated(&fixture, &compact, "access", NONCE)
                .await
                .unwrap_err(),
            expected
        );
    }
    let compact = token(&key, "key", base_claims(&fixture.server.issuer, NOW));
    assert_eq!(
        validated(&fixture, &compact, "access", "other-nonce")
            .await
            .unwrap_err(),
        OidcError::NonceMismatch
    );
    let mut claims = base_claims(&fixture.server.issuer, NOW);
    claims.as_object_mut().unwrap().remove("sub");
    let compact = token(&key, "key", claims);
    assert_eq!(
        validated(&fixture, &compact, "access", NONCE)
            .await
            .unwrap_err(),
        OidcError::MissingClaim("sub")
    );
}

#[tokio::test]
async fn clock_boundaries_use_the_injected_manual_clock() {
    let key = SignatureTestKey::generate(SignatureAlgorithm::EdDsa).unwrap();
    let fixture = fixture_with(
        SignatureAlgorithm::EdDsa,
        vec![jwks(&[jwk(&key, "key")])],
        10_000,
    )
    .await;
    let issuer = fixture.server.issuer.clone();
    let mint = |iat, exp, nbf| {
        let mut claims = base_claims(&issuer, iat);
        claims["exp"] = json!(exp);
        if let Some(nbf) = nbf {
            claims["nbf"] = json!(nbf);
        }
        token(&key, "key", claims)
    };
    fixture
        .clock
        .set(chrono::DateTime::from_timestamp(10_000, 0).unwrap());
    let expiring = mint(9_900, 9_940, None);
    assert_eq!(
        validated(&fixture, &expiring, "access", NONCE)
            .await
            .unwrap_err(),
        OidcError::Expired
    );
    fixture
        .clock
        .set(chrono::DateTime::from_timestamp(9_941, 0).unwrap());
    validated(&fixture, &mint(9_900, 10_000, None), "access", NONCE)
        .await
        .unwrap();
    fixture
        .clock
        .set(chrono::DateTime::from_timestamp(10_000, 0).unwrap());
    assert_eq!(
        validated(&fixture, &mint(10_061, 10_400, None), "access", NONCE)
            .await
            .unwrap_err(),
        OidcError::IssuedInFuture
    );
    assert_eq!(
        validated(
            &fixture,
            &mint(10_000, 10_400, Some(10_061)),
            "access",
            NONCE
        )
        .await
        .unwrap_err(),
        OidcError::NotYetValid
    );
    fixture
        .clock
        .set(chrono::DateTime::from_timestamp(200_000, 0).unwrap());
    assert_eq!(
        validated(&fixture, &mint(100_000, 200_300, None), "access", NONCE,)
            .await
            .unwrap_err(),
        OidcError::IssuedTooLongAgo
    );
}

#[tokio::test]
async fn at_hash_is_bound_to_access_token_and_algorithm() {
    let key = SignatureTestKey::generate(SignatureAlgorithm::Es384).unwrap();
    let fixture = fixture_with(
        SignatureAlgorithm::Es384,
        vec![jwks(&[jwk(&key, "key")])],
        NOW,
    )
    .await;
    let issuer = fixture.server.issuer.clone();
    let with_hash = |access: &str| {
        let mut hasher = Sha384Hasher::new();
        hasher.update(access.as_bytes());
        let digest = hasher.finalize();
        let mut claims = base_claims(&issuer, NOW);
        claims["at_hash"] = json!(encode(&digest[..24]));
        token(&key, "key", claims)
    };
    let good = with_hash("access");
    validated(&fixture, &good, "access", NONCE).await.unwrap();
    assert_eq!(
        validated(&fixture, &good, "replaced-access", NONCE)
            .await
            .unwrap_err(),
        OidcError::AccessTokenHashMismatch
    );
    let mut claims = base_claims(&issuer, NOW);
    claims["at_hash"] = json!("not-the-right-digest");
    let wrong = token(&key, "key", claims);
    assert_eq!(
        validated(&fixture, &wrong, "access", NONCE)
            .await
            .unwrap_err(),
        OidcError::AccessTokenHashMismatch
    );

    let ed25519 = SignatureTestKey::generate(SignatureAlgorithm::EdDsa).unwrap();
    let ed_fixture = fixture_with(
        SignatureAlgorithm::EdDsa,
        vec![jwks(&[jwk(&ed25519, "key")])],
        NOW,
    )
    .await;
    let mut claims = base_claims(&ed_fixture.server.issuer, NOW);
    claims["at_hash"] = json!(encode(&[0_u8; 16]));
    let ed_token = token(&ed25519, "key", claims);
    assert_eq!(
        validated(&ed_fixture, &ed_token, "access", NONCE)
            .await
            .unwrap_err(),
        OidcError::AccessTokenHashUnsupported
    );
}

#[tokio::test]
async fn sha256_at_hash_is_bound_to_access_token_and_digest() {
    const ACCESS_TOKEN: &str = "access-token";

    for algorithm in [
        SignatureAlgorithm::Rs256,
        SignatureAlgorithm::Ps256,
        SignatureAlgorithm::Es256,
    ] {
        let key = SignatureTestKey::generate(algorithm).unwrap();
        let fixture = fixture_with(algorithm, vec![jwks(&[jwk(&key, "key")])], NOW).await;
        let issuer = fixture.server.issuer.clone();

        let mut hasher = Sha256Hasher::new();
        hasher.update(ACCESS_TOKEN.as_bytes());
        let digest = hasher.finalize();
        let mut claims = base_claims(&issuer, NOW);
        claims["at_hash"] = json!(encode(&digest[..16]));
        let good = token(&key, "key", claims);
        validated(&fixture, &good, ACCESS_TOKEN, NONCE)
            .await
            .unwrap_or_else(|error| panic!("{algorithm:?}: {error:?}"));

        assert_eq!(
            validated(&fixture, &good, "replaced-access-token", NONCE)
                .await
                .unwrap_err(),
            OidcError::AccessTokenHashMismatch,
            "{algorithm:?}: a replaced access token must be rejected"
        );

        let mut tampered = digest;
        tampered[0] ^= 1;
        let mut claims = base_claims(&issuer, NOW);
        claims["at_hash"] = json!(encode(&tampered[..16]));
        let wrong_digest = token(&key, "key", claims);
        assert_eq!(
            validated(&fixture, &wrong_digest, ACCESS_TOKEN, NONCE)
                .await
                .unwrap_err(),
            OidcError::AccessTokenHashMismatch,
            "{algorithm:?}: a tampered digest must be rejected"
        );

        let mut sha384 = Sha384Hasher::new();
        sha384.update(ACCESS_TOKEN.as_bytes());
        let sha384 = sha384.finalize();
        let mut claims = base_claims(&issuer, NOW);
        claims["at_hash"] = json!(encode(&sha384[..16]));
        let wrong_algorithm = token(&key, "key", claims);
        assert_eq!(
            validated(&fixture, &wrong_algorithm, ACCESS_TOKEN, NONCE)
                .await
                .unwrap_err(),
            OidcError::AccessTokenHashMismatch,
            "{algorithm:?}: a SHA-384 digest cannot stand in for SHA-256"
        );
    }
}

#[test]
fn compact_jws_and_header_bounds_are_enforced() {
    let oversized_token = format!("e30.{}.AA", "a".repeat(64 * 1024));
    assert_eq!(
        UnverifiedIdToken::parse(&oversized_token).unwrap_err(),
        OidcError::IdTokenTooLarge
    );

    let oversized_header = format!(r#"{{"alg":"RS256","typ":"{}"}}"#, "a".repeat(8 * 1024));
    let token = format!("{}.e30.AA", encode(oversized_header.as_bytes()));
    assert!(token.len() < 64 * 1024);
    assert_eq!(
        UnverifiedIdToken::parse(&token).unwrap_err(),
        OidcError::InvalidJoseHeader
    );
}

#[tokio::test]
async fn jwks_rejects_more_than_64_keys() {
    let key = SignatureTestKey::generate(SignatureAlgorithm::Rs256).unwrap();
    let keys = vec![jwk(&key, "key"); 65];
    let fixture = fixture_with(SignatureAlgorithm::Rs256, vec![jwks(&keys)], NOW).await;

    assert_eq!(
        fixture
            .client
            .jwks_key_count(&fixture.metadata)
            .await
            .unwrap_err(),
        OidcError::InvalidJwks
    );
}

#[tokio::test]
async fn jose_rejects_none_extensions_wrong_typ_duplicates_and_duplicate_claims() {
    let key = SignatureTestKey::generate(SignatureAlgorithm::Es256).unwrap();
    let fixture = fixture_with(
        SignatureAlgorithm::Es256,
        vec![jwks(&[jwk(&key, "key")])],
        NOW,
    )
    .await;
    let issuer = fixture.server.issuer.clone();
    let valid_claims = base_claims(&issuer, NOW);
    for (header, expected) in [
        (
            json!({ "alg": "none", "kid": "key" }),
            OidcError::UnsupportedAlgorithm,
        ),
        (
            json!({ "alg": "ES256", "kid": "key", "crit": ["exp"] }),
            OidcError::InvalidJoseHeader,
        ),
        (
            json!({ "alg": "ES256", "kid": "key", "typ": "at+jwt" }),
            OidcError::InvalidJoseHeader,
        ),
        (
            json!({ "alg": "ES256", "kid": "key", "jku": "https://evil.example/keys" }),
            OidcError::InvalidJoseHeader,
        ),
    ] {
        let compact = signed_with_header(&key, &header, &valid_claims);
        assert_eq!(
            validated(&fixture, &compact, "access", NONCE)
                .await
                .unwrap_err(),
            expected
        );
    }
    let header = encode(br#"{"alg":"ES256","alg":"ES256","kid":"key"}"#);
    let payload = encode(json!(valid_claims).to_string().as_bytes());
    let message = format!("{header}.{payload}");
    let signature = key.sign(message.as_bytes()).unwrap();
    let duplicate_header = format!("{message}.{}", encode(&signature));
    assert_eq!(
        validated(&fixture, &duplicate_header, "access", NONCE)
            .await
            .unwrap_err(),
        OidcError::InvalidJoseHeader
    );
    let duplicate_claim = encode(
        format!(
            "{{\"iss\":\"{issuer}\",\"sub\":\"first\",\"sub\":\"second\",\"aud\":\"{CLIENT_ID}\",\"iat\":{NOW},\"exp\":{},\"nonce\":\"{NONCE}\"}}",
            NOW + 300
        )
        .as_bytes(),
    );
    let message = format!(
        "{}.{}",
        encode(br#"{"alg":"ES256","kid":"key","typ":"JWT"}"#),
        duplicate_claim
    );
    let signature = key.sign(message.as_bytes()).unwrap();
    let duplicate_claims = format!("{message}.{}", encode(&signature));
    assert_eq!(
        validated(&fixture, &duplicate_claims, "access", NONCE)
            .await
            .unwrap_err(),
        OidcError::MalformedClaims
    );
}

#[tokio::test]
async fn userinfo_subject_must_match_the_already_verified_subject() {
    let key = SignatureTestKey::generate(SignatureAlgorithm::EdDsa).unwrap();
    let fixture = fixture_with(
        SignatureAlgorithm::EdDsa,
        vec![jwks(&[jwk(&key, "key")])],
        NOW,
    )
    .await;
    let compact = token(&key, "key", base_claims(&fixture.server.issuer, NOW));
    let verified = validated(&fixture, &compact, "access", NONCE)
        .await
        .unwrap();
    fixture
        .client
        .validate_userinfo_subject(&verified, Some("exact-subject"))
        .unwrap();
    assert_eq!(
        fixture
            .client
            .validate_userinfo_subject(&verified, Some("another-subject"))
            .unwrap_err(),
        OidcError::UserInfoSubjectMismatch
    );
    assert_eq!(
        fixture
            .client
            .validate_userinfo_subject(&verified, None)
            .unwrap_err(),
        OidcError::InvalidUserInfoSubject
    );
}

#[tokio::test]
async fn metadata_from_another_client_or_issuer_is_refused_before_use() {
    let key = SignatureTestKey::generate(SignatureAlgorithm::Rs256).unwrap();
    let first = fixture_with(
        SignatureAlgorithm::Rs256,
        vec![jwks(&[jwk(&key, "key")])],
        NOW,
    )
    .await;
    let second = fixture_with(
        SignatureAlgorithm::Rs256,
        vec![jwks(&[jwk(&key, "key")])],
        NOW,
    )
    .await;
    let compact = token(&key, "key", base_claims(&first.server.issuer, NOW));
    assert_eq!(
        first
            .client
            .validate_id_token(&second.metadata, &compact, "access", NONCE)
            .await
            .unwrap_err(),
        OidcError::DiscoveryIssuerMismatch
    );
    assert_eq!(
        first
            .client
            .token_request(
                &second.metadata,
                "code",
                "https://app.example/callback",
                &"a".repeat(43)
            )
            .unwrap_err(),
        OidcError::DiscoveryIssuerMismatch
    );
}
