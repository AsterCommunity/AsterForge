#![expect(
    clippy::let_underscore_must_use,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use std::num::{NonZeroU32, NonZeroU64};

use aster_forge_cache::{
    CacheBackend, GcraFallback, GcraLimitConfig, GcraLimiter, MemoryCache, RedisEvictionPolicy,
};
use aster_forge_crypto::{
    PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor, hash_password,
};

use super::*;
use crate::credentials::{Admission, Admitted, LoginStore};
use aster_forge_db::testing::interleave::{Scenario, ScenarioTask};
use aster_forge_utils::time::ManualClock;

use crate::credentials::{
    AttemptBucket, LoginBackoffPolicy, PasswordHashConcurrency, PasswordWorkError,
};
use aster_forge_crypto::PasswordHashVerification;

/// `value` as a request's resolved client address (no trusted proxies: the peer is the client).
pub(super) fn client(value: &str) -> aster_forge_utils::net::ClientAddress {
    aster_forge_utils::net::TrustedProxies::default().client_address(value.parse().unwrap(), [])
}

const NOW: i64 = 1_800_000_000;
const SOURCE: &str = "198.51.100.7";

/// `seconds` since the Unix epoch.
fn at(seconds: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp(seconds, 0).expect("in range")
}

/// A manual clock at `seconds` since the Unix epoch.
pub(super) fn fixed(seconds: i64) -> ManualClock {
    ManualClock::new(at(seconds))
}

fn policy(memory_kib: u32) -> PasswordHashPolicy {
    PasswordHashPolicy::new(
        PasswordHashWorkFactor::new(memory_kib, 1, 1, 32).unwrap(),
        PasswordHashVerificationLimits::new(64, 1, 1, 32).unwrap(),
    )
    .unwrap()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Account {
    id: u32,
    login: String,
    disabled: bool,
    hash: Option<String>,
}

impl CredentialAccount for Account {
    fn login_key(&self) -> &str {
        &self.login
    }

    fn password_hash(&self) -> Option<&str> {
        self.hash.as_deref()
    }
}

/// How often `job` queues for `hasher`'s hash budget (one permit), seen from outside: 0 when it
/// finishes while the permit is held elsewhere; else 1, once it is shown to finish ahead of a
/// waiter queued behind it, which keeps the permit it gets. A job that queues a second time would
/// wait behind that waiter forever: it panics after ten seconds.
///
/// It decides by wall-clock waits (200 ms for "finished while held", 50 ms for the waiter to
/// queue). A machine slower than that can only make a path that takes no permit count 1, a
/// failure to look into; it never makes a second queueing pass unseen.
async fn permits<T>(hasher: &PasswordHashRuntime, job: impl Future<Output = T>) -> (T, usize) {
    let scenario = Scenario::new();
    let acquired = scenario.arm(PERMIT_ACQUIRED).unwrap();
    // The budget, full: a job parked with the permit.
    let holder = hold(&scenario, hasher);
    let held = acquired.reached().await.unwrap();
    assert_full(hasher).await;
    let mut job = std::pin::pin!(job);
    if let Ok(output) = tokio::time::timeout(Duration::from_millis(200), &mut job).await {
        held.release();
        let _ = holder.join().await;
        return (output, 0);
    }
    // The waiter queues behind the job (the semaphore is first in, first out); parked once it
    // has the permit, it keeps it.
    let behind = hold(&scenario, hasher);
    tokio::time::sleep(Duration::from_millis(50)).await;
    held.release();
    let output = tokio::time::timeout(Duration::from_secs(10), job)
        .await
        .expect("the job queued for the budget a second time");
    acquired.reached().await.unwrap().release();
    let _ = (holder.join().await, behind.join().await);
    (output, 1)
}

/// The hash budget is full: a try for a permit is refused at once. Checked once a holder is
/// parked, so a fixture with a second permit can't make "takes no permit" pass unseen.
async fn assert_full(hasher: &PasswordHashRuntime) {
    assert!(
        matches!(
            hasher.try_verify_password("password", "no hash").await,
            Err(PasswordWorkError::Busy)
        ),
        "the hash budget is full"
    );
}

/// The pause point right after the hash budget's permit is acquired.
const PERMIT_ACQUIRED: &str = "password_hash.permit_acquired";

/// A job of `hasher`'s in `scenario`, which takes the permit and stops at [`PERMIT_ACQUIRED`]
/// (its verification then fails: the hash is no hash).
fn hold(
    scenario: &Scenario,
    hasher: &PasswordHashRuntime,
) -> ScenarioTask<Result<PasswordHashVerification, PasswordWorkError>> {
    let hasher = hasher.clone();
    scenario.spawn("holder", async move {
        hasher.verify_password("password", "no hash").await
    })
}

/// A store that admits every login and replaces every hash, for any account type.
struct Admitting;

impl<A> LoginStore<A> for Admitting {
    type Refusal = Infallible;
    type Error = Infallible;

    fn refusal(
        &self,
        _: &A,
    ) -> impl Future<Output = Result<Option<Infallible>, Infallible>> + Send {
        std::future::ready(Ok(None))
    }

    fn replace_hash(
        &self,
        _: &A,
        _: &PasswordHash,
    ) -> impl Future<Output = Result<(), Infallible>> + Send {
        std::future::ready(Ok(()))
    }
}

/// Admits `accepted` through a store that admits every login: the admitted login, and how many
/// hashes the admission ran (counted at the hash budget's permit, [`PERMIT_ACQUIRED`]).
pub(super) async fn admit_counting<P, A>(
    verifier: &CredentialVerifier<P>,
    accepted: VerifiedCredential<A, P::Identifier>,
) -> (Admitted<A, P::Identifier>, usize)
where
    P: IdentifierParser + Clone + Send + Sync + 'static,
    P::Identifier: Send + 'static,
    A: Send + 'static,
{
    let scenario = Scenario::new();
    let permit = scenario.arm(PERMIT_ACQUIRED).unwrap();
    permit.pass(usize::MAX);
    let verifier = verifier.clone();
    let admission = scenario
        .spawn("admit", async move {
            verifier.admit(accepted, &Admitting).await.unwrap()
        })
        .join()
        .await
        .unwrap();
    let admitted = match admission {
        Admission::Admitted(admitted) => admitted,
        Admission::Refused(never) => match never {},
    };
    (admitted, permit.hits())
}

struct Fixture {
    verifier: CredentialVerifier<UsernamePolicy>,
    accounts: Vec<(&'static str, Account)>,
    lookups: Arc<AtomicUsize>,
}

/// An attempt bucket no test of the other rules empties: 1000 attempts at once.
pub(super) fn roomy_bucket() -> AttemptBucket {
    AttemptBucket {
        limit: GcraLimitConfig::new(NonZeroU64::MIN, NonZeroU32::new(1000).unwrap()).unwrap(),
        fallback: GcraFallback::Local,
    }
}

/// A memory GCRA limiter reading `clock`.
pub(super) async fn limiter(clock: ManualClock) -> GcraLimiter {
    let cache: Arc<dyn CacheBackend> = Arc::new(MemoryCache::new(
        60,
        aster_forge_cache::CacheMetrics::disabled(),
    ));
    GcraLimiter::new(
        cache,
        RedisEvictionPolicy::RequireNoEviction,
        Arc::new(clock),
    )
    .await
    .unwrap()
}

async fn fixture(threshold: u32, concurrency: u32) -> Fixture {
    fixture_with(
        threshold,
        concurrency,
        limiter(fixed(NOW)).await,
        roomy_bucket(),
    )
    .await
}

/// A fixture whose attempt buckets are `attempts` on `limiter`.
async fn fixture_with(
    threshold: u32,
    concurrency: u32,
    limiter: GcraLimiter,
    attempts: AttemptBucket,
) -> Fixture {
    let cache: Arc<dyn CacheBackend> = Arc::new(MemoryCache::new(
        3_600,
        aster_forge_cache::CacheMetrics::disabled(),
    ));
    let backoff = LoginBackoff::new(
        cache,
        limiter,
        aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test.login"),
        LoginBackoffPolicy::new(
            crate::credentials::BackoffThreshold::try_from(u64::from(threshold)).unwrap(),
            crate::credentials::BackoffSeconds::secs::<900>(),
            crate::credentials::BackoffSeconds::secs::<2>(),
            crate::credentials::BackoffSeconds::secs::<60>(),
            attempts,
        )
        .unwrap(),
        Arc::new(fixed(NOW)),
    );
    let hasher = PasswordHashRuntime::with_policy(
        PasswordHashConcurrency::try_from(u64::from(concurrency)).unwrap(),
        policy(8),
    );
    let hash = hash_password("right horse", &policy(8)).unwrap();
    Fixture {
        verifier: CredentialVerifier::new(hasher, backoff, UsernamePolicy::ASCII_4_TO_16)
            .await
            .unwrap(),
        accounts: vec![
            (
                "alice",
                Account {
                    id: 1,
                    login: "alice".into(),
                    disabled: false,
                    hash: Some(hash.clone()),
                },
            ),
            (
                "dora",
                Account {
                    id: 2,
                    login: "dora".into(),
                    disabled: true,
                    hash: Some(hash),
                },
            ),
            (
                "extern",
                Account {
                    id: 3,
                    login: "extern".into(),
                    disabled: false,
                    hash: None,
                },
            ),
        ],
        lookups: Arc::new(AtomicUsize::new(0)),
    }
}

fn parsed(identifier: &str) -> LoginIdentifier {
    LoginIdentifier::parse(identifier, &UsernamePolicy::ASCII_4_TO_16).unwrap()
}

impl Fixture {
    async fn verify(
        &self,
        identifier: &str,
        password: &str,
    ) -> CredentialOutcome<Account, LoginIdentifier> {
        self.verify_from(identifier, password, SOURCE).await
    }

    async fn verify_from(
        &self,
        identifier: &str,
        password: &str,
        source: &str,
    ) -> CredentialOutcome<Account, LoginIdentifier> {
        let lookups = Arc::clone(&self.lookups);
        let accounts = self.accounts.clone();
        self.verifier
            .verify(
                CredentialAttempt {
                    identifier,
                    password,
                    source: client(source),
                },
                |identifier: &LoginIdentifier| {
                    lookups.fetch_add(1, Ordering::SeqCst);
                    let found = accounts
                        .iter()
                        .find(|(name, _)| *name == identifier.canonical())
                        .map(|(_, account)| account.clone());
                    async move { Ok::<_, Infallible>(found) }
                },
            )
            .await
            .unwrap()
    }

    fn lookups(&self) -> usize {
        self.lookups.load(Ordering::SeqCst)
    }
}

fn rejected(
    outcome: &CredentialOutcome<Account, LoginIdentifier>,
) -> Option<CredentialRejectionReason> {
    match outcome {
        CredentialOutcome::Rejected(rejection) => Some(rejection.reason()),
        _ => None,
    }
}

/// Forwards to a memory cache and reports each read, so a test knows an
/// attempt has passed its first backoff check (one deadline read) without
/// relying on scheduling.
struct SignallingCache {
    inner: MemoryCache,
    reads: tokio::sync::mpsc::UnboundedSender<()>,
}

#[async_trait::async_trait]
impl CacheBackend for SignallingCache {
    fn backend_name(&self) -> &'static str {
        "signalling"
    }
    fn scope(&self) -> aster_forge_cache::CacheScope {
        self.inner.scope()
    }
    async fn health_check(&self) -> aster_forge_cache::Result<()> {
        self.inner.health_check().await
    }
    async fn get_bytes(&self, key: &str) -> Option<Vec<u8>> {
        let value = self.inner.get_bytes(key).await;
        let _ = self.reads.send(());
        value
    }
    async fn take_bytes(&self, key: &str) -> Option<Vec<u8>> {
        self.inner.take_bytes(key).await
    }
    async fn set_bytes(&self, key: &str, value: Vec<u8>, ttl_secs: Option<u64>) {
        self.inner.set_bytes(key, value, ttl_secs).await;
    }
    async fn set_bytes_if_absent(
        &self,
        key: &str,
        value: Vec<u8>,
        ttl_secs: Option<u64>,
    ) -> aster_forge_cache::SetIfAbsent {
        self.inner.set_bytes_if_absent(key, value, ttl_secs).await
    }
    async fn increment(&self, key: &str, delta: u64, ttl_secs: Option<u64>) -> Option<u64> {
        self.inner.increment(key, delta, ttl_secs).await
    }
    async fn check_gcra_support(
        &self,
        eviction: aster_forge_cache::RedisEvictionPolicy,
    ) -> Result<(), aster_forge_cache::GcraStartupError> {
        self.inner.check_gcra_support(eviction).await
    }

    async fn gcra_acquire(
        &self,
        ready: &aster_forge_cache::GcraReady,
        key: &str,
        limit: aster_forge_cache::GcraLimit,
        clock: &dyn aster_forge_utils::time::TimeSource,
        fallback: aster_forge_cache::GcraFallback,
    ) -> Result<aster_forge_cache::GcraOutcome, aster_forge_cache::GcraError> {
        self.inner
            .gcra_acquire(ready, key, limit, clock, fallback)
            .await
    }
    async fn delete(&self, key: &str) {
        self.inner.delete(key).await;
    }
    async fn lookup_in_group(
        &self,
        group: &aster_forge_cache::CacheGroup,
        leaf: &str,
    ) -> aster_forge_cache::GroupLookup {
        self.inner.lookup_in_group(group, leaf).await
    }
    async fn fill_in_group(
        &self,
        fill: aster_forge_cache::GroupFill,
        value: Vec<u8>,
        ttl_secs: Option<u64>,
    ) -> aster_forge_cache::FillOutcome {
        self.inner.fill_in_group(fill, value, ttl_secs).await
    }
    async fn delete_in_group(&self, group: &aster_forge_cache::CacheGroup, leaves: &[&str]) {
        self.inner.delete_in_group(group, leaves).await;
    }
    async fn invalidate_group(&self, group: &aster_forge_cache::CacheGroup) {
        self.inner.invalidate_group(group).await;
    }
}

mod account_bucket;
mod admission;
mod backoff;
mod exact;
mod outcomes;
mod stored_hashes;
