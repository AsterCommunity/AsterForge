//! Login failure backoff keyed by submitted identifier and client source, and the attempt bucket
//! of each identifier.

use std::net::{IpAddr, Ipv6Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use aster_forge_cache::{CacheBackend, GcraDecision, GcraFallback, GcraLimitConfig, GcraLimiter};

use aster_forge_logging::{FailureEdge, FailureRun, Recovery};
use aster_forge_utils::net::ClientAddress;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::TimeSource;

use crate::credentials::{BackoffSeconds, BackoffThreshold, CredentialIdentifier};
use crate::{AuthError, Result};

/// Upper bound for the doublings between a policy's initial delay and its cap: the cap may be at
/// most `initial_delay × 2^16`, so the schedule reaches its cap by the `threshold + 16`-th
/// failure.
pub const MAX_LOGIN_BACKOFF_DOUBLINGS: u32 = 16;

/// IPv6 sources are grouped by their /64, the usual allocation for one subscriber.
const IPV6_SOURCE_NETWORK_MASK: u128 = u128::MAX << 64;

/// The failure threshold both products use: the third failure inside the window starts the
/// backoff.
pub const DEFAULT_LOGIN_BACKOFF_THRESHOLD: BackoffThreshold = BackoffThreshold::new::<3>();
/// The window both products count failures in: 15 minutes.
pub const DEFAULT_LOGIN_BACKOFF_WINDOW: BackoffSeconds = BackoffSeconds::secs::<{ 15 * 60 }>();
/// The first backoff both products use: 2 seconds, doubling with each further failure.
pub const DEFAULT_LOGIN_BACKOFF_INITIAL_DELAY: BackoffSeconds = BackoffSeconds::secs::<2>();
/// The longest backoff both products use: 60 seconds.
pub const DEFAULT_LOGIN_BACKOFF_MAX_DELAY: BackoffSeconds = BackoffSeconds::secs::<60>();

/// The attempt bucket of each identifier ([`LoginBackoff`]): its limit, a product's
/// `[rate_limit]` tier (validated when it loads), and what it does while a shared Redis is
/// unavailable.
///
/// The product chooses the fallback; Forge has no default (47, 2026-12-12). Each value trades:
///
/// - [`GcraFallback::Local`], the products' choice (availability first): while Redis is down each
///   instance decides on its own bucket, which multiplies the guessing budget by the number of
///   instances for as long as the outage lasts.
/// - [`GcraFallback::Refuse`], the strict one: a Redis outage refuses every password sign-in
///   until Redis is back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttemptBucket {
    /// Attempts at once, then the rate, per identifier.
    pub limit: GcraLimitConfig,
    /// What decides while a shared Redis is unavailable.
    pub fallback: GcraFallback,
}

/// Failure threshold, window and delay schedule of a [`LoginBackoff`], and the attempt bucket of
/// each identifier. The window and the cap become cache lifetimes (counters live for two
/// windows), which [`BackoffSeconds`] keeps in a range every cache backend represents: a lifetime
/// the backend cannot represent would expire at once and silently disable the backoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoginBackoffPolicy {
    threshold: BackoffThreshold,
    window: BackoffSeconds,
    initial_delay: BackoffSeconds,
    max_delay: BackoffSeconds,
    attempts: AttemptBucket,
}

impl LoginBackoffPolicy {
    /// Creates a policy: the `threshold`-th failure inside `window` starts a backoff of
    /// `initial_delay`, each further failure doubles it, capped at `max_delay`; and every attempt
    /// on one identifier, from any source, takes one attempt of that identifier's `attempts`
    /// bucket.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::InvalidPolicy`] when the cap is below the initial delay or more than
    /// [`MAX_LOGIN_BACKOFF_DOUBLINGS`] doublings above it. Each value's own range is its type's.
    pub const fn new(
        threshold: BackoffThreshold,
        window: BackoffSeconds,
        initial_delay: BackoffSeconds,
        max_delay: BackoffSeconds,
        attempts: AttemptBucket,
    ) -> Result<Self> {
        let (initial, cap) = (initial_delay.as_secs(), max_delay.as_secs());
        if cap < initial {
            return Err(AuthError::InvalidPolicy);
        }
        // An overflowing limit means every representable cap is within it.
        if let Some(largest_cap) = initial.checked_mul(1 << MAX_LOGIN_BACKOFF_DOUBLINGS)
            && cap > largest_cap
        {
            return Err(AuthError::InvalidPolicy);
        }
        Ok(Self {
            threshold,
            window,
            initial_delay,
            max_delay,
            attempts,
        })
    }

    /// Failures inside the window that start the first backoff.
    #[must_use]
    pub const fn threshold(&self) -> BackoffThreshold {
        self.threshold
    }

    /// How long a failure keeps counting.
    #[must_use]
    pub const fn window(&self) -> BackoffSeconds {
        self.window
    }

    /// Backoff started by the threshold failure.
    #[must_use]
    pub const fn initial_delay(&self) -> BackoffSeconds {
        self.initial_delay
    }

    /// Longest backoff any failure starts.
    #[must_use]
    pub const fn max_delay(&self) -> BackoffSeconds {
        self.max_delay
    }

    fn window_seconds(&self) -> u64 {
        self.window.as_secs()
    }

    fn max_delay_seconds(&self) -> u64 {
        self.max_delay.as_secs()
    }

    /// Backoff started when a failure brings the count inside the window to `failures`, or `None`
    /// below the threshold.
    #[must_use]
    pub fn delay_for(&self, failures: u32) -> Option<u64> {
        let doublings = failures.checked_sub(self.threshold.get::<u32>())?;
        Some(
            1_u64
                .checked_shl(doublings)
                .and_then(|factor| self.initial_delay.as_secs().checked_mul(factor))
                .map_or(self.max_delay_seconds(), |delay| {
                    delay.min(self.max_delay_seconds())
                }),
        )
    }

    /// The first failure count whose delay reaches the cap; counting further changes nothing.
    fn saturating_count(&self) -> u32 {
        let mut count = self.threshold.get::<u32>();
        while self
            .delay_for(count)
            .is_some_and(|delay| delay < self.max_delay_seconds())
        {
            // `delay_for` reaches the cap long before `u32::MAX`: the delay doubles per failure.
            let Some(next) = count.checked_add(1) else {
                break;
            };
            count = next;
        }
        count
    }
}

/// The bucket one login attempt is counted in: a parsed identifier and a client source.
///
/// The identifier is a [`CredentialIdentifier`], so a raw string cannot reach a bucket:
///
/// - A [`LoginIdentifier`] is bucketed under its canonical key: spelling variants the product
///   resolves to one account (`Alice`, ` alice `, `ALICE`; an address in any ASCII case) share one
///   bucket.
/// - An [`ExactIdentifier`] is bucketed under its namespace and its value as given: `My.Dav` and
///   `my.dav` are two buckets, and the same value in another namespace, or equal to a username, is
///   another bucket.
///
/// The key hashes that material as given and transforms nothing itself. Pass the same key to
/// [`LoginBackoff::check`], [`LoginBackoff::record_failure`] and [`LoginBackoff::record_success`].
///
/// IPv4 sources are used whole, IPv6 sources are reduced to their /64, and IPv4-mapped IPv6
/// addresses (`::ffff:a.b.c.d`) count as the IPv4 address. Debug output never shows the identifier
/// or source.
///
/// [`LoginIdentifier`]: aster_forge_validation::identity::login::LoginIdentifier
/// [`ExactIdentifier`]: crate::credentials::ExactIdentifier
#[derive(Clone, PartialEq, Eq)]
pub struct LoginBackoffKey {
    digest: String,
}

impl LoginBackoffKey {
    /// The bucket for `identifier` submitted from `client`, the request's resolved client
    /// address (`aster_forge_middleware::client_ip`).
    #[must_use]
    pub fn new<I: CredentialIdentifier>(identifier: &I, client: ClientAddress) -> Self {
        let source = login_backoff_source(client.ip());
        Self::from_parts(&identifier.bucket_material(), &source.to_string())
    }

    /// Hashes the identifier's bucket material and the source label. The material comes first
    /// and the label after the last newline, so no material/label pair can collide with another.
    /// A [`LoginIdentifier`]'s material is its canonical key (no newline, the digest input of
    /// earlier releases unchanged); an [`ExactIdentifier`]'s is `exact`, its namespace and its
    /// value on three lines, so the two kinds differ in their number of newlines.
    ///
    /// [`LoginIdentifier`]: aster_forge_validation::identity::login::LoginIdentifier
    /// [`ExactIdentifier`]: crate::credentials::ExactIdentifier
    fn from_parts(identifier: &str, source_label: &str) -> Self {
        Self {
            digest: aster_forge_crypto::sha256_hex(
                format!("{identifier}\n{source_label}").as_bytes(),
            ),
        }
    }
}

/// The address a source is bucketed under: IPv4 addresses unchanged, IPv4-mapped IPv6 addresses
/// (`::ffff:a.b.c.d`) as their IPv4 address, and other IPv6 addresses as the network address of
/// their /64, so rotating addresses inside one subscriber allocation does not reset the count.
fn login_backoff_source(source: IpAddr) -> IpAddr {
    match source.to_canonical() {
        IpAddr::V4(ip) => IpAddr::V4(ip),
        IpAddr::V6(ip) => IpAddr::V6(Ipv6Addr::from(u128::from(ip) & IPV6_SOURCE_NETWORK_MASK)),
    }
}

impl std::fmt::Debug for LoginBackoffKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("LoginBackoffKey(..)")
    }
}

/// Whether an attempt may proceed, or how long its bucket is backing off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginBackoffDecision {
    /// The bucket is not backing off.
    Allowed,
    /// The bucket is backing off.
    Backoff {
        /// Whole seconds until the next attempt is admitted (at least 1), for `Retry-After`.
        retry_after_seconds: u64,
    },
}

/// Login failure backoff over a shared cache.
///
/// Construct one per login surface at startup and share clones (all state is in the cache). The
/// product picks the `namespace` cache-key prefix; surfaces that share a namespace share buckets.
///
/// [`LoginBackoff`] slows password guessing against one account from one source: from the
/// policy's threshold of failures inside its window (3 within 15 minutes by default), further
/// attempts by that source on that identifier are refused for a doubling delay (2, 4, 8, 16, 32,
/// then 60 seconds by default). State lives in an [`aster_forge_cache::CacheBackend`], so a Redis
/// cache shares buckets across instances.
///
/// # Guarantee
///
/// A bucket is the product's parsed identifier (a canonical login identifier, or an exact
/// identifier in its namespace) together with the client source ([`LoginBackoffKey`]),
/// so a source in backoff never delays the same identifier from any other source, and nothing one
/// source does can lock the owner out elsewhere.
///
/// Spraying one identifier from many sources is bounded by the identifier's attempt bucket (the
/// policy's [`AttemptBucket`], a GCRA bucket on the product's [`GcraLimiter`] keyed by the
/// identifier alone): every attempt the backoff admits takes one attempt from it, from any source
/// and whatever its result (an accepted sign-in too), before any lookup or hash, so across all
/// sources an identifier gets at most the bucket's burst at once and then its rate.
///
/// Its price is the owner's, and it is accepted (47, 2026-12-12): many sources together, or one
/// that keeps up with the refill rate while it stays out of its own backoff, keep the owner's
/// password sign-in under this identifier refused for as long as they keep the bucket empty; each
/// refused attempt waits at most one refill interval. The owner still has the other identifier
/// (username or address), passkeys, external sign-in and the sessions already open. See #745 for
/// network ranges that skip the bucket. Empty buckets are logged at WARN at most once a minute
/// per process, with the refusals counted since the last WARN (never the identifier), so such a
/// lockout is visible. On a shared Redis every instance takes from one bucket; on the memory backend each
/// instance keeps its own, so N instances admit up to N times the burst and rate. While a shared
/// Redis is unavailable the bucket's [`AttemptBucket::fallback`] decides; a cache that gives no
/// decision (under [`GcraFallback::Refuse`], during an outage) refuses the attempt for one refill
/// interval. Only
/// [`CredentialVerifier::verify`](crate::credentials::CredentialVerifier::verify) takes from the
/// bucket.
///
/// # Product responsibilities
///
/// - Resolve the source with the same trusted-proxy rules as the IP rate limiter
///   (`aster_forge_middleware::client_ip::actix`), so an untrusted peer cannot choose its bucket
///   with a spoofed `X-Forwarded-For`.
/// - Call [`LoginBackoff::check`] before any account lookup or password hash, and skip recording
///   while it reports a backoff: blocked attempts are neither counted nor extend the delay.
/// - Decide what a failure is. Record unknown identifiers exactly like wrong passwords so the
///   backoff cannot reveal which identifiers exist, and call [`LoginBackoff::record_success`] as
///   soon as the password matches, before account-state policy (disabled, pending, banned) runs, so
///   an owner who knows the password is never pushed into backoff.
/// - Keep entry points, ordering against captcha and token buckets, and how a backoff is rendered
///   (status, `Retry-After`, error codes). Different identifiers for one account (username and
///   email) are separate buckets; linking them would reveal which email belongs to which username.
///
/// # Counting window
///
/// Failures are counted per window-long epoch of the injected [`TimeSource`] (`now / window`). A
/// failure counts during its own epoch and the next one, so between one and two windows: a source
/// that keeps failing at the cap stays at the cap across window boundaries, and a source that
/// stops failing for two windows starts over.
///
/// # Storage
///
/// State lives in an [`aster_forge_cache::CacheBackend`] (memory or Redis) under at most four
/// keys per bucket, normally three: one counter per live epoch, written with the cache's atomic
/// [`increment`](aster_forge_cache::CacheBackend::increment) (so concurrent failures on several
/// instances are all counted exactly), and one key holding the backoff deadline. [`check`]
/// reads only the deadline. The epoch read also includes the next one, so an instance whose
/// clock runs behind another sharing the cache still counts failures written "in the future".
/// Cache keys hash the identifier and source together; neither reaches the cache backend in
/// clear text.
///
/// [`check`]: LoginBackoff::check
#[derive(Clone)]
pub struct LoginBackoff {
    store: Option<Store>,
    /// Whether a clock before the Unix epoch was already reported: it repeats on every attempt,
    /// so it warns once per backoff (clones share it) and repeats at DEBUG.
    pre_epoch_warned: Arc<AtomicBool>,
    /// Whether the attempt bucket is giving no decision (clones share it).
    bucket_edge: Arc<FailureEdge>,
    /// Bucket-empty refusals and their rate-limited WARN (clones share it).
    empty_buckets: Arc<EmptyBuckets>,
}

/// At most one WARN about empty attempt buckets per process in this many seconds.
const EMPTY_BUCKET_WARN_INTERVAL_SECS: u64 = 60;

/// Bucket-empty refusals since the last WARN, and the Unix second the next WARN may be logged.
#[derive(Default)]
struct EmptyBuckets {
    refusals: AtomicU64,
    next_warn_at: AtomicU64,
}

#[derive(Clone)]
struct Store {
    cache: Arc<dyn CacheBackend>,
    limiter: GcraLimiter,
    namespace: ReverseDns,
    policy: LoginBackoffPolicy,
    /// The process's time source, the one its `aster_forge_db::clock::Clock` wraps (#443).
    clock: Arc<dyn TimeSource>,
}

impl LoginBackoff {
    /// An enabled backoff on `cache` under the `namespace` key prefix (`com.example.drive.login`,
    /// say; surfaces that share it share buckets), with the identifiers' attempt buckets on
    /// `limiter` (the product's one [`GcraLimiter`], built on the same cache), reading `clock`:
    /// the process's one time source, the same `Arc<dyn TimeSource>` its
    /// `aster_forge_db::clock::Clock` wraps (`SystemClock` in production, a test's `ManualClock`),
    /// so a test moves the backoff's time with everything else (#443).
    #[must_use]
    pub fn new(
        cache: Arc<dyn CacheBackend>,
        limiter: GcraLimiter,
        namespace: ReverseDns,
        policy: LoginBackoffPolicy,
        clock: Arc<dyn TimeSource>,
    ) -> Self {
        Self {
            store: Some(Store {
                cache,
                limiter,
                namespace,
                policy,
                clock,
            }),
            pre_epoch_warned: Arc::default(),
            bucket_edge: Arc::default(),
            empty_buckets: Arc::default(),
        }
    }

    /// A backoff that always allows and records nothing, and takes from no attempt bucket, for
    /// deployments with rate limiting off. It reads no time.
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            store: None,
            pre_epoch_warned: Arc::default(),
            bucket_edge: Arc::default(),
            empty_buckets: Arc::default(),
        }
    }

    /// Whether this backoff counts and blocks at all.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.store.is_some()
    }

    /// Reports whether the key's bucket is backing off. Call it before any account lookup or
    /// password hash; an attempt it rejects must not be recorded.
    ///
    /// Reads one key: the deadline the latest failure wrote. An attempt exactly at the deadline is
    /// allowed. `retry_after_seconds` is at least 1 and at most the policy's maximum delay, even
    /// when another instance with a clock running ahead wrote the deadline.
    ///
    /// Fails open: the cache backend reports read failures as misses, so a cache outage, like a
    /// disabled backoff or a clock before the Unix epoch, yields [`LoginBackoffDecision::Allowed`].
    /// Products that must not lose the throttle during an outage need their own fallback (for
    /// example an IP rate limit in front). The call has no side effects, so cancelling it is safe.
    pub async fn check(&self, key: &LoginBackoffKey) -> LoginBackoffDecision {
        let Some((store, now)) = self.store_and_now() else {
            return LoginBackoffDecision::Allowed;
        };
        let Some(blocked_until) = store
            .cache
            .get_bytes(&store.deadline_key(key))
            .await
            .as_deref()
            .and_then(parse_deadline)
        else {
            return LoginBackoffDecision::Allowed;
        };
        if blocked_until > now {
            LoginBackoffDecision::Backoff {
                retry_after_seconds: blocked_until
                    .saturating_sub(now)
                    .min(store.policy.max_delay_seconds()),
            }
        } else {
            LoginBackoffDecision::Allowed
        }
    }

    /// Counts one failure in the key's bucket and returns the backoff it started, if any.
    ///
    /// The failure is counted with one atomic increment, so concurrent failures are all counted
    /// exactly; the count is the sum of the current, previous and next epochs' counters. The
    /// backoff deadline is then written with a plain set: when several failures of one source race,
    /// the deadline left is the one written last, which may be a racer's shorter backoff, but the
    /// count stays exact, so the next failure applies the correct escalation. (Such races need
    /// attempts that all passed [`check`](Self::check) before any was recorded, which no
    /// check-then-record design can prevent; product rate limits bound them.)
    ///
    /// If the future is dropped after the increment, the failure counts but its backoff is not
    /// written until the next failure. Cache write failures are dropped like that too; a counter
    /// the cache cannot increment (a value it did not write, an outage of a backend without
    /// fallback), a disabled backoff or a clock before the Unix epoch records nothing. All of these
    /// return [`LoginBackoffDecision::Allowed`] or under-count, never over-count.
    pub async fn record_failure(&self, key: &LoginBackoffKey) -> LoginBackoffDecision {
        let Some((store, now)) = self.store_and_now() else {
            return LoginBackoffDecision::Allowed;
        };
        let window = store.policy.window_seconds();
        // The window is at least one second (`BackoffSeconds`), so the division always succeeds.
        let epoch = now.checked_div(window).unwrap_or_default();
        // A counter is read as the next epoch's, its own, and the previous epoch's: two windows
        // after the start of its epoch at most.
        let counter_ttl = window.saturating_mul(2);
        let Some(current) = store
            .cache
            .increment(&store.counter_key(key, epoch), 1, Some(counter_ttl))
            .await
        else {
            // Per request during a cache outage, which the cache itself reports.
            aster_forge_logging::debug!(
                "login failure backoff could not count a failure; allowing"
            );
            return LoginBackoffDecision::Allowed;
        };
        let mut failures = current;
        for neighbour in [epoch.checked_sub(1), epoch.checked_add(1)]
            .into_iter()
            .flatten()
        {
            if let Some(count) = store
                .cache
                .get_bytes(&store.counter_key(key, neighbour))
                .await
                .as_deref()
                .and_then(aster_forge_cache::parse_counter)
            {
                failures = failures.saturating_add(count);
            }
        }
        let failures = u32::try_from(failures)
            .unwrap_or(u32::MAX)
            .min(store.policy.saturating_count());
        let Some(delay) = store.policy.delay_for(failures) else {
            return LoginBackoffDecision::Allowed;
        };
        store
            .cache
            .set_bytes(
                &store.deadline_key(key),
                now.saturating_add(delay).to_be_bytes().to_vec(),
                Some(delay),
            )
            .await;
        aster_forge_logging::debug!(
            failures,
            backoff_ms = delay.saturating_mul(1000),
            "login identifier and source entered failure backoff"
        );
        LoginBackoffDecision::Backoff {
            retry_after_seconds: delay,
        }
    }

    /// Forgets the key's failures and backoff after its password was accepted.
    ///
    /// Only this identifier and source are reset. Other sources' buckets for the same identifier
    /// are kept: they never delay this source, and clearing them would give an attacker a fresh
    /// budget every time the owner signs in.
    ///
    /// Best effort: a disabled backoff or a clock before the Unix epoch leaves the bucket as it was.
    /// The keys are deleted with one non-atomic `delete_many`, so a failed or cancelled delete can
    /// leave the bucket uncleared, partly cleared or fully cleared. Failures left behind still
    /// count, so the owner's next wrong passwords can reach the threshold sooner than after a
    /// complete reset. A failure racing the reset is either counted afterwards or cleared with it.
    pub async fn record_success(&self, key: &LoginBackoffKey) {
        let Some((store, now)) = self.store_and_now() else {
            return;
        };
        let epoch = now
            .checked_div(store.policy.window_seconds())
            .unwrap_or_default();
        let mut keys: Vec<String> = [epoch.checked_sub(1), Some(epoch), epoch.checked_add(1)]
            .into_iter()
            .flatten()
            .map(|counter_epoch| store.counter_key(key, counter_epoch))
            .collect();
        keys.push(store.deadline_key(key));
        store.cache.delete_many(&keys).await;
    }

    /// Takes one attempt from `identifier`'s attempt bucket, from any source: `Some` with the
    /// whole seconds until the bucket admits the next attempt when it is empty, or when the cache
    /// gave no decision (then one refill interval). `None` admits the attempt, as does a disabled
    /// backoff.
    ///
    /// An empty bucket is reported by [`report_empty_bucket`](Self::report_empty_bucket): a WARN
    /// at most once a minute, so a distributed lockout is visible.
    pub(crate) async fn take_account_attempt<I: CredentialIdentifier>(
        &self,
        identifier: &I,
    ) -> Option<u64> {
        let store = self.store.as_ref()?;
        let AttemptBucket { limit, fallback } = store.policy.attempts;
        let digest = aster_forge_crypto::sha256_hex(identifier.bucket_material().as_bytes());
        let refill = Duration::from_secs(limit.seconds_per_request().get());
        let retry_after = match store
            .limiter
            .acquire(&store.attempts_key(&digest), limit, fallback)
            .await
            .map(|outcome| outcome.decision())
        {
            Ok(GcraDecision::Allowed { .. }) => {
                self.bucket_decides();
                return None;
            }
            Ok(GcraDecision::Limited { retry_after }) => {
                self.bucket_decides();
                self.report_empty_bucket(store, retry_after);
                retry_after
            }
            // A full bucket map refuses a new bucket; the cache logs and counts it.
            Ok(GcraDecision::Refused { .. }) => refill,
            Err(error) => {
                let error = &error as &dyn std::error::Error;
                if self.bucket_edge.failed() == FailureRun::Started {
                    aster_forge_logging::warn!(
                        error,
                        "login attempt bucket gave no decision; refusing"
                    );
                } else {
                    aster_forge_logging::debug!(
                        error,
                        "login attempt bucket gave no decision; refusing"
                    );
                }
                refill
            }
        };
        let rounded_up = u64::from(retry_after.subsec_nanos() > 0);
        Some(retry_after.as_secs().saturating_add(rounded_up))
    }

    /// The bucket decided: the end of a stretch without decisions is reported once.
    fn bucket_decides(&self) {
        if self.bucket_edge.recovered() == Recovery::RunEnded {
            aster_forge_logging::info!("login attempt bucket decides again");
        }
    }

    /// Logs a bucket-empty refusal: at WARN at most once a minute per process (clones share it),
    /// with the refusals counted since the last WARN, at DEBUG otherwise. It names no
    /// identifier and writes nothing to the cache, so an attack cannot make it cost more.
    fn report_empty_bucket(&self, store: &Store, retry_after: Duration) {
        let report = &self.empty_buckets;
        report.refusals.fetch_add(1, Ordering::Relaxed);
        let now = crate::shared::time::unix_seconds(&*store.clock)
            .ok()
            .and_then(|seconds| u64::try_from(seconds).ok());
        let due = report.next_warn_at.load(Ordering::Relaxed);
        // A next-WARN time more than one interval ahead means the clock stepped back (it ran
        // fast, then was corrected): warn now instead of staying silent until it catches up.
        let warn_now = now.is_some_and(|now| {
            (now >= due || due > now.saturating_add(EMPTY_BUCKET_WARN_INTERVAL_SECS))
                && report
                    .next_warn_at
                    .compare_exchange(
                        due,
                        now.saturating_add(EMPTY_BUCKET_WARN_INTERVAL_SECS),
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    )
                    .is_ok()
        });
        if warn_now {
            let refusals = report.refusals.swap(0, Ordering::Relaxed);
            aster_forge_logging::warn!(
                refusals,
                "login attempt buckets ran empty: many attempts on one identifier, a distributed \
                 guess or lockout"
            );
        } else {
            let retry_after_ms =
                aster_forge_utils::numbers::duration_to_u64_millis_saturating(retry_after);
            aster_forge_logging::debug!(retry_after_ms, "login attempt bucket is empty");
        }
    }

    /// The store and the current time, or `None` when disabled. A clock before the Unix epoch
    /// fails open: the backoff is a throttle, and every other time-based check fails with it.
    fn store_and_now(&self) -> Option<(&Store, u64)> {
        let store = self.store.as_ref()?;
        // Whole seconds, rounded down: the backoff counts in seconds.
        let Some(now) = crate::shared::time::unix_seconds(&*store.clock)
            .ok()
            .and_then(|seconds| u64::try_from(seconds).ok())
        else {
            if self.pre_epoch_warned.swap(true, Ordering::Relaxed) {
                aster_forge_logging::debug!(
                    "login failure backoff skipped: clock is before the Unix epoch"
                );
            } else {
                aster_forge_logging::warn!(
                    "login failure backoff skipped: clock is before the Unix epoch"
                );
            }
            return None;
        };
        Some((store, now))
    }
}

impl std::fmt::Debug for LoginBackoff {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LoginBackoff")
            .field("enabled", &self.store.is_some())
            .field("policy", &self.store.as_ref().map(|store| store.policy))
            .finish_non_exhaustive()
    }
}

impl Store {
    fn counter_key(&self, key: &LoginBackoffKey, epoch: u64) -> String {
        format!("{}:{}:failures:{epoch}", self.namespace, key.digest)
    }

    fn deadline_key(&self, key: &LoginBackoffKey) -> String {
        format!("{}:{}:backoff", self.namespace, key.digest)
    }

    /// The attempt bucket of the identifier whose bucket material hashes to `digest`: no source,
    /// so every source shares it, and the identifier never reaches the cache in clear text.
    fn attempts_key(&self, digest: &str) -> String {
        format!("{}:{digest}:attempts", self.namespace)
    }
}

/// Parses a deadline written by [`LoginBackoff::record_failure`] (big-endian Unix seconds);
/// foreign or truncated values are ignored.
fn parse_deadline(value: &[u8]) -> Option<u64> {
    Some(u64::from_be_bytes(value.try_into().ok()?))
}

#[cfg(test)]
mod event_tests;

#[cfg(test)]
mod tests;
