//! Fixed wire vectors from the previous JWT codec, independently checked with Python's
//! stdlib hmac/hashlib. They pin access and refresh compatibility for all three algorithms.

#![expect(clippy::string_slice, reason = "test code: a panic fails the test")]

use crate::shared::*;
use crate::tokens::*;
use aster_forge_utils::time::ManualClock;
use std::sync::Arc;

/// A signer whose pairs are issued at `at` (Unix seconds): the clock the session store's row
/// gives in production.
struct Clocked {
    signer: JwtSigner,
    at: i64,
}

fn clocked(key: JwtKey, domain: JwtDomain, at: i64, ids: Arc<dyn IdSource>) -> Clocked {
    Clocked {
        signer: JwtSigner::with_ids(key, domain, ids),
        at,
    }
}

impl Clocked {
    /// The pair of one session, issued at `self.at`.
    fn issue(
        &self,
        subject: AccountPublicId,
        session: SessionId,
        version: SessionVersion,
        restriction: Restriction,
        lifetimes: TokenLifetimes,
    ) -> Result<AuthTokenPair> {
        let expiry = |lifetime: TokenLifetime| self.at.saturating_add(lifetime.get::<i64>());
        self.signer.sign_pair(&super::PairClaims {
            subject,
            session,
            version,
            restriction,
            refresh_jti: self.signer.next_refresh_jti()?,
            issued_at: self.at,
            access_expires_at: expiry(lifetimes.access),
            refresh_expires_at: expiry(lifetimes.refresh),
        })
    }
}

const NOW: i64 = 1_700_000_000;

/// A clock fixed at `seconds` since the Unix epoch.
fn fixed(seconds: i64) -> ManualClock {
    ManualClock::new(chrono::DateTime::from_timestamp(seconds, 0).expect("in range"))
}
const KEY: &[u8] = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const ACCESS: &str = "eyJzdWIiOiJkYmY5YTVhYy1hMzZhLTRiZmItOGQ2NS00ZTlhODk1NGI3NDEiLCJzaWQiOiJzZXNzaW9uLTEiLCJzZXNzaW9uX3ZlcnNpb24iOjcsInRva2VuX3R5cGUiOiJhY2Nlc3MiLCJyZXN0cmljdGlvbiI6Im5vbmUiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6MTcwMDAwMDA2MCwiaXNzIjoiaXNzdWVyIiwiYXVkIjoibG9jYWwtd2ViIn0";
const REFRESH: &str = "eyJzdWIiOiJkYmY5YTVhYy1hMzZhLTRiZmItOGQ2NS00ZTlhODk1NGI3NDEiLCJzaWQiOiJzZXNzaW9uLTEiLCJzZXNzaW9uX3ZlcnNpb24iOjcsInRva2VuX3R5cGUiOiJyZWZyZXNoIiwianRpIjoicmVmcmVzaC1qdGktc2VjcmV0IiwicmVzdHJpY3Rpb24iOiJub25lIiwiaWF0IjoxNzAwMDAwMDAwLCJleHAiOjE3MDAwMDA2MDAsImlzcyI6Imlzc3VlciIsImF1ZCI6ImxvY2FsLXdlYiJ9";

struct FixedIds;
impl IdSource for FixedIds {
    fn next_id(&self) -> Result<RefreshJti> {
        RefreshJti::new("refresh-jti-secret")
    }
}

const LIFETIMES: TokenLifetimes = TokenLifetimes {
    access: TokenLifetime::secs::<60>(),
    refresh: TokenLifetime::secs::<600>(),
};

fn domain(algorithm: JwtAlgorithm) -> JwtDomain {
    JwtDomain::new("issuer", "local-web")
        .unwrap()
        .with_algorithm(algorithm)
}

fn signer(key: JwtKey, domain: JwtDomain) -> Clocked {
    clocked(key, domain, NOW, Arc::new(FixedIds))
}

fn issue(signer: &Clocked) -> Result<AuthTokenPair> {
    signer.issue(
        "dbf9a5ac-a36a-4bfb-8d65-4e9a8954b741"
            .parse::<AccountPublicId>()
            .unwrap(),
        SessionId::new("session-1").unwrap(),
        SessionVersion::new(7),
        Restriction::None,
        LIFETIMES,
    )
}

#[test]
fn every_runtime_algorithm_preserves_wire_format_and_rejects_wrong_keys_and_algorithms() {
    for (algorithm, header, access_signature, refresh_signature) in [
        (
            JwtAlgorithm::Hs256,
            "eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzI1NiJ9",
            "4tscGQh0Rs5glljYCulEdJmIp08Kz-uCtkNpdTvm9lM",
            "apD7hXCtk10TFWpQCyyC5j-Pyw4e4LIp0RYO6T6jYO8",
        ),
        (
            JwtAlgorithm::Hs384,
            "eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzM4NCJ9",
            "mj4bu-ObU4W9O66PUa1gQCEIXzNNDZVZC-mgc_K19cKlDbzYeqXQlUX-XOM1KWT0",
            "uDHfw1P2JuOWqV1J5nGxEkB3bi76d60YgL4UoQMmK9rBsbASRH0tEZrx7NWph0iw",
        ),
        (
            JwtAlgorithm::Hs512,
            "eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzUxMiJ9",
            "XCuS61q9Y6qLQQJ9Cn-_DtPIw4YH6_jr7apjTcHAh9uW-I_X7Kxi8ZC8xpw4JvfR4OqWmIB6E7TmzK-h13lIsw",
            "krMOWvvNHLtRAm9ASCnkALALTOU263qMMcrPjtFWtNIzYzk90xQBULNwDm_fLyXx3WVpg44-lTOpgHB_cWPbqQ",
        ),
    ] {
        let domain = domain(algorithm);
        let pair = issue(&signer(JwtKey::hmac(KEY).unwrap(), domain.clone())).unwrap();
        let validator = JwtVerifier::new(
            JwtKey::hmac(KEY).unwrap(),
            domain.clone(),
            JwtLeeway::secs::<0>(),
            Arc::new(fixed(NOW)),
        );
        let wrong_key = JwtVerifier::new(
            JwtKey::hmac([b'z'; 64]).unwrap(),
            domain,
            JwtLeeway::secs::<0>(),
            Arc::new(fixed(NOW)),
        );
        for (token, payload, signature, kind) in [
            (
                &pair.access_token,
                ACCESS,
                access_signature,
                AuthTokenType::Access,
            ),
            (
                &pair.refresh_token,
                REFRESH,
                refresh_signature,
                AuthTokenType::Refresh,
            ),
        ] {
            let legacy = format!("{header}.{payload}.{signature}");
            assert_eq!(*token, legacy, "{algorithm:?} {kind:?}");
            let verified = validator.verify(&legacy, kind).unwrap();
            assert_eq!(
                verified.claims().sub.to_string(),
                "dbf9a5ac-a36a-4bfb-8d65-4e9a8954b741"
            );
            assert!(matches!(
                wrong_key.verify(token, kind),
                Err(AuthError::InvalidToken)
            ));
            // Replace the first signature character with a different one.
            let first = if signature.starts_with('a') { 'b' } else { 'a' };
            let tampered = format!("{header}.{payload}.{first}{}", &signature[1..]);
            assert!(matches!(
                validator.verify(&tampered, kind),
                Err(AuthError::InvalidToken)
            ));

            for other in [
                JwtAlgorithm::Hs256,
                JwtAlgorithm::Hs384,
                JwtAlgorithm::Hs512,
            ] {
                if other != algorithm {
                    let other = JwtVerifier::new(
                        JwtKey::hmac(KEY).unwrap(),
                        self::domain(other),
                        JwtLeeway::secs::<0>(),
                        Arc::new(fixed(NOW)),
                    );
                    assert!(matches!(
                        other.verify(token, kind),
                        Err(AuthError::AlgorithmMismatch)
                    ));
                }
            }
            for header in [
                "eyJ0eXAiOiJKV1QiLCJhbGciOiJSUzI1NiJ9", // RS256
                "eyJ0eXAiOiJKV1QiLCJhbGciOiJFUzI1NiJ9", // ES256
                "eyJ0eXAiOiJKV1QiLCJhbGciOiJFZERTQSJ9", // EdDSA
            ] {
                let foreign = format!("{header}.{payload}.{signature}");
                assert!(matches!(
                    validator.verify(&foreign, kind),
                    Err(AuthError::AlgorithmMismatch)
                ));
            }
        }
    }
}

#[test]
fn runtime_algorithm_enforces_its_minimum_key_size_for_both_operations() {
    for (algorithm, minimum) in [
        (JwtAlgorithm::Hs256, 32),
        (JwtAlgorithm::Hs384, 48),
        (JwtAlgorithm::Hs512, 64),
    ] {
        assert_eq!(algorithm.minimum_key_bytes(), minimum);
        let domain = domain(algorithm);
        let key = JwtKey::hmac(vec![42; minimum]).unwrap();
        let pair = issue(&signer(key.clone(), domain.clone())).unwrap();
        let verifier = JwtVerifier::new(
            key,
            domain.clone(),
            JwtLeeway::secs::<0>(),
            Arc::new(fixed(NOW)),
        );
        assert!(
            verifier
                .verify(&pair.access_token, AuthTokenType::Access)
                .is_ok()
        );
        let longer = JwtKey::hmac(vec![42; minimum + 1]).unwrap();
        let longer_pair = issue(&signer(longer.clone(), domain.clone())).unwrap();
        let longer_verifier = JwtVerifier::new(
            longer,
            domain.clone(),
            JwtLeeway::secs::<0>(),
            Arc::new(fixed(NOW)),
        );
        assert!(
            longer_verifier
                .verify(&longer_pair.access_token, AuthTokenType::Access)
                .is_ok()
        );
        if minimum == 32 {
            assert!(matches!(
                JwtKey::hmac([42; 31]).unwrap_err(),
                AuthError::KeyTooShort
            ));
        } else {
            let key = JwtKey::hmac(vec![42; minimum - 1]).unwrap();
            assert!(matches!(
                issue(&signer(key.clone(), domain.clone())),
                Err(AuthError::KeyTooShort)
            ));
            let verifier =
                JwtVerifier::new(key, domain, JwtLeeway::secs::<0>(), Arc::new(fixed(NOW)));
            assert!(matches!(
                verifier.verify(&pair.access_token, AuthTokenType::Access),
                Err(AuthError::KeyTooShort)
            ));
        }
    }
}

#[test]
fn hmac_key_construction_classifies_short_keys_without_exposing_them() {
    for length in [0, 1, 16, 31] {
        let error = JwtKey::hmac(vec![42; length]).unwrap_err();
        assert!(matches!(error, AuthError::KeyTooShort));
        assert!(error.to_string().contains("key is too short"));
    }
    for length in [32, 33, 48, 64, 65] {
        assert_eq!(
            format!("{:?}", JwtKey::hmac(vec![42; length]).unwrap()),
            "JwtKey(<redacted>)"
        );
    }
}
