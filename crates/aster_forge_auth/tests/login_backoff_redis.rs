//! Login failure backoff against a real Redis (requires Docker): the same contract as the memory
//! cache, including concurrent failures racing on Redis `SET NX`; and the attempt bucket while
//! Redis is down (no container), under each fallback.

mod login_backoff_support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use aster_forge_cache::CacheBackend;
use aster_forge_test::{redis::RedisTestContainer, suite::TestContainerSuite};

/// The Redis cache [`create_cache`](aster_forge_cache::create_cache) builds for `url`: the one
/// constructor (#614).
async fn connect_redis(
    url: &str,
    default_ttl: u64,
) -> Result<std::sync::Arc<dyn aster_forge_cache::CacheBackend>, aster_forge_cache::CacheError> {
    aster_forge_cache::create_cache(
        &aster_forge_cache::CacheConfig {
            backend: "redis".to_owned(),
            endpoint: url.into(),
            default_ttl,
        },
        aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
        aster_forge_cache::CacheMetrics::disabled(),
    )
    .await
}

fn test_suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("asterforge-auth"))
}

/// The shared container keeps data across runs, so namespaces are unique per test process.
fn unique_namespace() -> aster_forge_utils::reverse_dns::ReverseDns {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    aster_forge_utils::reverse_dns::ReverseDns::parse(&format!(
        "com.example.it.p{}.u{}.c{}",
        std::process::id(),
        aster_forge_utils::id::new_uuid().replace('-', ""),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ))
    .expect("a namespace")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redis_cache_satisfies_the_backoff_contract() {
    let container = RedisTestContainer::start(test_suite()).await;
    let url = container.url().to_string();
    login_backoff_support::run_all(&unique_namespace(), || {
        let url = url.clone();
        async move {
            let cache: Arc<dyn CacheBackend> = connect_redis(&url, 60)
                .await
                .expect("Redis cache should connect to the test container");
            cache
        }
    })
    .await;
}

/// No account matches: every attempt costs the dummy hash and is rejected, unless a limit
/// answers first.
struct NoAccount;

impl aster_forge_auth::credentials::CredentialAccount for NoAccount {
    fn login_key(&self) -> &'static str {
        ""
    }

    fn password_hash(&self) -> Option<&str> {
        None
    }
}

/// A verifier whose attempt bucket (2 at once, then one a minute) lives on a Redis that is down:
/// a cache built under `FallbackToMemory` while nothing listens, so every GCRA acquisition meets
/// the outage and the bucket's `fallback` decides (#614).
async fn verifier_during_a_redis_outage(
    fallback: aster_forge_cache::GcraFallback,
) -> aster_forge_auth::credentials::CredentialVerifier<
    aster_forge_validation::identity::username::UsernamePolicy,
> {
    use aster_forge_auth::credentials::{
        AttemptBucket, BackoffSeconds, BackoffThreshold, CredentialVerifier, LoginBackoff,
        LoginBackoffPolicy, PasswordHashConcurrency, PasswordHashRuntime,
    };
    let cache = aster_forge_cache::create_cache(
        &aster_forge_cache::CacheConfig {
            backend: "redis".to_owned(),
            endpoint: "redis://127.0.0.1:1".into(),
            default_ttl: 60,
        },
        aster_forge_cache::CacheBackendFailurePolicy::FallbackToMemory,
        aster_forge_cache::CacheMetrics::disabled(),
    )
    .await
    .expect("an unreachable Redis starts the cache on its fallback");
    let clock: Arc<dyn aster_forge_utils::time::TimeSource> =
        Arc::new(aster_forge_utils::time::SystemClock);
    let limiter = aster_forge_cache::GcraLimiter::new(
        Arc::clone(&cache),
        aster_forge_cache::RedisEvictionPolicy::RequireNoEviction,
        Arc::clone(&clock),
    )
    .await
    .expect("the checks wait for Redis");
    let policy = LoginBackoffPolicy::new(
        BackoffThreshold::new::<16>(),
        BackoffSeconds::secs::<900>(),
        BackoffSeconds::secs::<2>(),
        BackoffSeconds::secs::<60>(),
        AttemptBucket {
            limit: aster_forge_cache::GcraLimitConfig::new(
                std::num::NonZeroU64::new(60).unwrap(),
                std::num::NonZeroU32::new(2).unwrap(),
            )
            .unwrap(),
            fallback,
        },
    )
    .unwrap();
    let hasher = PasswordHashRuntime::with_policy(
        PasswordHashConcurrency::new::<1>(),
        aster_forge_crypto::PasswordHashPolicy::new(
            aster_forge_crypto::PasswordHashWorkFactor::new(8, 1, 1, 32).unwrap(),
            aster_forge_crypto::PasswordHashVerificationLimits::new(64, 1, 1, 32).unwrap(),
        )
        .unwrap(),
    );
    CredentialVerifier::new(
        hasher,
        LoginBackoff::new(cache, limiter, unique_namespace(), policy, clock),
        aster_forge_validation::identity::username::UsernamePolicy::ASCII_4_TO_16,
    )
    .await
    .unwrap()
}

/// How each attempt on `alice` from its own source ends: `Some(seconds)` when a limit answered.
async fn outage_attempts(
    verifier: &aster_forge_auth::credentials::CredentialVerifier<
        aster_forge_validation::identity::username::UsernamePolicy,
    >,
    count: u8,
) -> Vec<Option<u64>> {
    use aster_forge_auth::credentials::{CredentialAttempt, CredentialOutcome};
    let mut answers = Vec::new();
    for host in 1..=count {
        let outcome = verifier
            .verify(
                CredentialAttempt {
                    identifier: "alice",
                    password: "a password",
                    source: aster_forge_utils::net::TrustedProxies::default()
                        .client_address(std::net::IpAddr::from([198, 51, 100, host]), []),
                },
                |_| async { Ok::<Option<NoAccount>, std::convert::Infallible>(None) },
            )
            .await
            .unwrap();
        answers.push(match outcome {
            CredentialOutcome::Backoff {
                retry_after_seconds,
            } => Some(retry_after_seconds),
            CredentialOutcome::Rejected(_) => None,
            CredentialOutcome::Accepted(_) => panic!("no account matches"),
        });
    }
    answers
}

/// `Refuse` (the strict choice): while Redis is down every attempt is refused, for one refill
/// interval, before any lookup or hash.
#[tokio::test]
async fn under_refuse_a_redis_outage_refuses_every_attempt() {
    let verifier = verifier_during_a_redis_outage(aster_forge_cache::GcraFallback::Refuse).await;
    assert_eq!(outage_attempts(&verifier, 3).await, [Some(60); 3]);
}

/// `Local` (the products' choice): while Redis is down this instance's local bucket decides,
/// with the same limit.
#[tokio::test]
async fn under_local_a_redis_outage_decides_on_the_local_bucket() {
    let verifier = verifier_during_a_redis_outage(aster_forge_cache::GcraFallback::Local).await;
    assert_eq!(outage_attempts(&verifier, 3).await, [None, None, Some(60)]);
}
