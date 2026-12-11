//! The DEBUG event of every [`CredentialVerifier::verify`] outcome (#294): its classification
//! fields, never the identifier, the password or the source.

use std::net::IpAddr;
use std::sync::Arc;

use aster_forge_cache::{CacheBackend, CacheMetrics, MemoryCache};
use aster_forge_crypto::{
    PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor, hash_password,
};
use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;
use aster_forge_utils::time::ManualClock;

use super::*;
use crate::credentials::{LoginBackoffPolicy, PasswordHashConcurrency};

const PASSWORD: &str = "canary horse";

#[derive(Debug)]
struct Account {
    login: &'static str,
    hash: String,
}

impl CredentialAccount for Account {
    fn login_key(&self) -> &str {
        self.login
    }

    fn password_hash(&self) -> Option<&str> {
        Some(&self.hash)
    }
}

fn policy() -> PasswordHashPolicy {
    PasswordHashPolicy::new(
        PasswordHashWorkFactor::new(8, 1, 1, 32).unwrap(),
        PasswordHashVerificationLimits::new(64, 1, 1, 32).unwrap(),
    )
    .unwrap()
}

async fn verifier() -> CredentialVerifier<UsernamePolicy> {
    let cache: Arc<dyn CacheBackend> = Arc::new(MemoryCache::new(3_600, CacheMetrics::disabled()));
    let backoff = LoginBackoff::new(
        cache,
        aster_forge_cache::GcraLimiter::new(
            std::sync::Arc::new(aster_forge_cache::MemoryCache::new(
                60,
                aster_forge_cache::CacheMetrics::disabled(),
            )),
            aster_forge_cache::RedisEvictionPolicy::RequireNoEviction,
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .unwrap(),
        aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test.login"),
        LoginBackoffPolicy::new(
            crate::credentials::BackoffThreshold::new::<1>(),
            crate::credentials::BackoffSeconds::secs::<900>(),
            crate::credentials::BackoffSeconds::secs::<2>(),
            crate::credentials::BackoffSeconds::secs::<60>(),
            LoginBackoffPolicy::default().account_limit(),
        )
        .unwrap(),
        Arc::new(ManualClock::new(
            chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
        )),
    );
    let hasher = PasswordHashRuntime::with_policy(PasswordHashConcurrency::new::<1>(), policy());
    CredentialVerifier::new(hasher, backoff, UsernamePolicy::ASCII_4_TO_16)
        .await
        .unwrap()
}

#[tokio::test]
async fn every_outcome_is_one_debug_event_without_the_credential() {
    let verifier = verifier().await;
    let hash = hash_password(PASSWORD, &policy()).unwrap();
    let source: IpAddr = "198.51.100.77".parse().unwrap();
    let attempt = |identifier, password| CredentialAttempt {
        identifier,
        password,
        source,
    };
    let logs = CapturedLogs::new();

    logs.capture_future(async {
        let found = |login: &'static str| {
            let hash = hash.clone();
            async move {
                Ok::<_, std::io::Error>(Some(Account {
                    login,
                    hash: hash.clone(),
                }))
            }
        };
        // Accepted, with the stored hash current.
        let outcome = verifier
            .verify(attempt("canarya", PASSWORD), |_| found("canarya"))
            .await
            .unwrap();
        assert!(matches!(outcome, CredentialOutcome::Accepted(_)));
        // Unparsable: rejected before any lookup.
        let outcome = verifier
            .verify(attempt("x", PASSWORD), |_| found("x"))
            .await
            .unwrap();
        assert!(matches!(outcome, CredentialOutcome::Rejected(_)));
        // A wrong password starts the backoff (threshold 1); the next attempt is backed off.
        let outcome = verifier
            .verify(attempt("canaryb", "canary-wrong"), |_| found("canaryb"))
            .await
            .unwrap();
        assert!(matches!(outcome, CredentialOutcome::Rejected(_)));
        let outcome = verifier
            .verify(attempt("canaryb", PASSWORD), |_| found("canaryb"))
            .await
            .unwrap();
        assert!(matches!(outcome, CredentialOutcome::Backoff { .. }));
        // The product's lookup failed.
        let error = verifier
            .verify(attempt("canaryc", PASSWORD), |_| async {
                Err::<Option<Account>, _>(std::io::Error::other("canary lookup"))
            })
            .await
            .unwrap_err();
        assert!(matches!(error, CredentialError::Lookup(_)));
    })
    .await;

    let events: Vec<_> = logs
        .events()
        .into_iter()
        .filter(|event| event.message == "credential verified")
        .collect();
    let fields: Vec<_> = events
        .iter()
        .map(|event| {
            assert_eq!(event.level, Level::Debug);
            (
                event.field("outcome").unwrap(),
                event
                    .field("reason")
                    .or(event.field("error_kind"))
                    .or(event.field("needs_rehash")),
            )
        })
        .collect();
    assert_eq!(
        fields,
        [
            ("accepted", Some("false")),
            ("rejected", Some("malformed_identifier")),
            ("rejected", Some("wrong_password")),
            ("backoff", None),
            ("error", Some("lookup")),
        ]
    );
    let wait_ms: u64 = events[3].field("retry_after_ms").unwrap().parse().unwrap();
    assert!((1_000..=60_000).contains(&wait_ms), "{wait_ms}");
    let text = logs.text();
    for secret in ["canary", "198.51.100.77"] {
        assert!(!text.contains(secret), "{secret} in {text}");
    }
}

#[tokio::test]
async fn a_verified_credential_hides_the_account_and_identifier_in_debug() {
    let verifier = verifier().await;
    let hash = hash_password(PASSWORD, &policy()).unwrap();
    let outcome = verifier
        .verify(
            CredentialAttempt {
                identifier: "canary@example.com",
                password: PASSWORD,
                source: "198.51.100.77".parse().unwrap(),
            },
            // A derived `Debug` that prints the login and the hash.
            |_| {
                let hash = hash.clone();
                async move {
                    Ok::<_, std::convert::Infallible>(Some(Account {
                        login: "canary@example.com",
                        hash,
                    }))
                }
            },
        )
        .await
        .unwrap();
    let CredentialOutcome::Accepted(credential) = outcome else {
        panic!("accepted");
    };
    let debug = format!("{credential:?}");
    assert_eq!(
        debug,
        "VerifiedCredential { account: \"<redacted>\", identifier: \"<redacted>\", needs_rehash: false }"
    );
    assert!(!debug.contains(&hash), "{debug}");
}

/// An exact namespace's parser (#379), for the exact path's events.
#[derive(Debug)]
struct ExactAccounts;

impl IdentifierParser for ExactAccounts {
    type Identifier = crate::credentials::ExactIdentifier;

    fn parse_identifier(&self, submitted: &str) -> Option<crate::credentials::ExactIdentifier> {
        crate::credentials::ExactIdentifier::new(
            aster_forge_utils::reverse_dns::ReverseDns::new("com.example.drive.webdav"),
            submitted,
        )
        .ok()
    }
}

/// The exact path logs the same events as the login path, with neither the identifier, its
/// namespace, the password nor the source.
#[tokio::test]
async fn exact_outcomes_are_the_same_debug_events_without_the_credential() {
    let cache: Arc<dyn CacheBackend> = Arc::new(MemoryCache::new(3_600, CacheMetrics::disabled()));
    let backoff = LoginBackoff::new(
        cache,
        aster_forge_cache::GcraLimiter::new(
            std::sync::Arc::new(aster_forge_cache::MemoryCache::new(
                60,
                aster_forge_cache::CacheMetrics::disabled(),
            )),
            aster_forge_cache::RedisEvictionPolicy::RequireNoEviction,
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .unwrap(),
        aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test.login"),
        LoginBackoffPolicy::new(
            crate::credentials::BackoffThreshold::new::<1>(),
            crate::credentials::BackoffSeconds::secs::<900>(),
            crate::credentials::BackoffSeconds::secs::<2>(),
            crate::credentials::BackoffSeconds::secs::<60>(),
            LoginBackoffPolicy::default().account_limit(),
        )
        .unwrap(),
        Arc::new(ManualClock::new(
            chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
        )),
    );
    let hasher = PasswordHashRuntime::with_policy(PasswordHashConcurrency::new::<1>(), policy());
    let verifier = CredentialVerifier::new(hasher, backoff, ExactAccounts)
        .await
        .unwrap();
    let hash = hash_password(PASSWORD, &policy()).unwrap();
    let source: IpAddr = "198.51.100.77".parse().unwrap();
    let attempt = |identifier, password| CredentialAttempt {
        identifier,
        password,
        source,
    };
    let found = |login: &'static str| {
        let hash = hash.clone();
        async move { Ok::<_, std::io::Error>(Some(Account { login, hash })) }
    };
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        let outcome = verifier
            .verify(attempt("Canary.Dav@host", PASSWORD), |_| {
                found("Canary.Dav@host")
            })
            .await
            .unwrap();
        assert!(matches!(outcome, CredentialOutcome::Accepted(_)));
        let outcome = verifier
            .verify(attempt("canary\u{200B}dav", PASSWORD), |_| found("x"))
            .await
            .unwrap();
        assert!(matches!(outcome, CredentialOutcome::Rejected(_)));
        // Another case of a stored name: an unknown account, which starts the backoff.
        let outcome = verifier
            .verify(attempt("canary.dav@host", PASSWORD), |_| {
                found("Canary.Dav@host")
            })
            .await
            .unwrap();
        assert!(matches!(outcome, CredentialOutcome::Rejected(_)));
        let outcome = verifier
            .verify(attempt("canary.dav@host", PASSWORD), |_| {
                found("canary.dav@host")
            })
            .await
            .unwrap();
        assert!(matches!(outcome, CredentialOutcome::Backoff { .. }));
    })
    .await;

    let events: Vec<_> = logs
        .events()
        .into_iter()
        .filter(|event| event.message == "credential verified")
        .collect();
    let fields: Vec<_> = events
        .iter()
        .map(|event| {
            assert_eq!(event.level, Level::Debug);
            (
                event.field("outcome").unwrap(),
                event.field("reason").or(event.field("needs_rehash")),
            )
        })
        .collect();
    assert_eq!(
        fields,
        [
            ("accepted", Some("false")),
            ("rejected", Some("malformed_identifier")),
            ("rejected", Some("unknown_account")),
            ("backoff", None),
        ]
    );
    let text = logs.text();
    for secret in ["anary", "Dav", "webdav", "198.51.100.77"] {
        assert!(!text.contains(secret), "{secret} in {text}");
    }
}
