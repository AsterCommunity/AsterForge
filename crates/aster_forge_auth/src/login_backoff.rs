//! Login failure backoff keyed by submitted identifier and client source.
//!
//! [`LoginBackoff`] slows password guessing against one account from one source: from the
//! policy's threshold of failures inside its window (3 within 15 minutes by default), further
//! attempts by that source on that identifier are refused for a doubling delay (2, 4, 8, 16, 32,
//! then 60 seconds by default). State lives in an [`aster_forge_cache::CacheBackend`], so a Redis
//! cache shares buckets across instances.
//!
//! # Guarantee
//!
//! A bucket is the product's parsed identifier (a canonical login identifier, or an exact
//! identifier in its namespace) together with the client source ([`LoginBackoffKey`]),
//! so a source in backoff never delays the same identifier from any other source, and nothing one
//! source does can lock the owner out elsewhere. Spraying one identifier from many sources is
//! slowed only per source; products bound it with the password-hash cost of every attempt and
//! their own captcha, token buckets and passkeys.
//!
//! # Product responsibilities
//!
//! - Resolve the source with the same trusted-proxy rules as the IP rate limiter
//!   (`aster_forge_middleware::actix::client_ip`), so an untrusted peer cannot choose its bucket
//!   with a spoofed `X-Forwarded-For`.
//! - Call [`LoginBackoff::check`] before any account lookup or password hash, and skip recording
//!   while it reports a backoff: blocked attempts are neither counted nor extend the delay.
//! - Decide what a failure is. Record unknown identifiers exactly like wrong passwords so the
//!   backoff cannot reveal which identifiers exist, and call [`LoginBackoff::record_success`] as
//!   soon as the password matches, before account-state policy (disabled, pending, banned) runs, so
//!   an owner who knows the password is never pushed into backoff.
//! - Keep entry points, ordering against captcha and token buckets, and how a backoff is rendered
//!   (status, `Retry-After`, error codes). Different identifiers for one account (username and
//!   email) are separate buckets; linking them would reveal which email belongs to which username.
//!
//! # Counting window
//!
//! Failures are counted per window-long epoch of the injected [`Clock`] (`now / window`). A
//! failure counts during its own epoch and the next one, so between one and two windows: a source
//! that keeps failing at the cap stays at the cap across window boundaries, and a source that
//! stops failing for two windows starts over.
//!
//! # Storage
//!
//! State lives in an [`aster_forge_cache::CacheBackend`] (memory or Redis) under at most four
//! keys per bucket, normally three: one counter per live epoch, written with the cache's atomic
//! [`increment`](aster_forge_cache::CacheBackend::increment) (so concurrent failures on several
//! instances are all counted exactly), and one key holding the backoff deadline. [`check`]
//! reads only the deadline. The epoch read also includes the next one, so an instance whose
//! clock runs behind another sharing the cache still counts failures written "in the future".
//! Cache keys hash the identifier and source together; neither reaches the cache backend in
//! clear text.
//!
//! [`check`]: LoginBackoff::check

use std::net::{IpAddr, Ipv6Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use aster_forge_cache::CacheBackend;

use aster_forge_utils::time::{Clock, SystemClock};

use crate::{AuthError, CredentialIdentifier, Result};

/// Upper bound for [`LoginBackoffPolicy::threshold`].
pub const MAX_LOGIN_BACKOFF_THRESHOLD: u32 = 16;

/// Upper bound for the doublings between a policy's initial delay and its cap: the cap may be at
/// most `initial_delay_seconds × 2^16`, so the schedule reaches its cap by the
/// `threshold + 16`-th failure.
pub const MAX_LOGIN_BACKOFF_DOUBLINGS: u32 = 16;

/// Upper bound for a policy's window and maximum delay (30 days). Both become cache TTLs
/// (counters live for two windows), which must stay representable by every cache backend: a TTL
/// the backend cannot represent would expire at once and silently disable the backoff.
pub const MAX_LOGIN_BACKOFF_SECONDS: u64 = 30 * 24 * 60 * 60;

/// IPv6 sources are grouped by their /64, the usual allocation for one subscriber.
const IPV6_SOURCE_NETWORK_MASK: u128 = u128::MAX << 64;

/// Failure threshold, window and delay schedule of a [`LoginBackoff`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoginBackoffPolicy {
    threshold: u32,
    window_seconds: u64,
    initial_delay_seconds: u64,
    max_delay_seconds: u64,
}

impl LoginBackoffPolicy {
    /// Creates a policy: the `threshold`-th failure inside `window_seconds` starts a backoff of
    /// `initial_delay_seconds`, each further failure doubles it, capped at `max_delay_seconds`.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::InvalidPolicy`] when `threshold` is zero or above
    /// [`MAX_LOGIN_BACKOFF_THRESHOLD`], the window or initial delay is zero, the window or cap is
    /// above [`MAX_LOGIN_BACKOFF_SECONDS`], or the cap is below the initial delay or more than
    /// [`MAX_LOGIN_BACKOFF_DOUBLINGS`] doublings above it.
    pub const fn new(
        threshold: u32,
        window_seconds: u64,
        initial_delay_seconds: u64,
        max_delay_seconds: u64,
    ) -> Result<Self> {
        if threshold == 0
            || threshold > MAX_LOGIN_BACKOFF_THRESHOLD
            || window_seconds == 0
            || window_seconds > MAX_LOGIN_BACKOFF_SECONDS
            || initial_delay_seconds == 0
            || max_delay_seconds < initial_delay_seconds
            || max_delay_seconds > MAX_LOGIN_BACKOFF_SECONDS
        {
            return Err(AuthError::InvalidPolicy);
        }
        // An overflowing limit means every representable cap is within it.
        if let Some(largest_cap) =
            initial_delay_seconds.checked_mul(1 << MAX_LOGIN_BACKOFF_DOUBLINGS)
            && max_delay_seconds > largest_cap
        {
            return Err(AuthError::InvalidPolicy);
        }
        Ok(Self {
            threshold,
            window_seconds,
            initial_delay_seconds,
            max_delay_seconds,
        })
    }

    /// Failures inside the window that start the first backoff.
    #[must_use]
    pub const fn threshold(&self) -> u32 {
        self.threshold
    }

    /// Seconds a failure keeps counting.
    #[must_use]
    pub const fn window_seconds(&self) -> u64 {
        self.window_seconds
    }

    /// Backoff started by the threshold failure.
    #[must_use]
    pub const fn initial_delay_seconds(&self) -> u64 {
        self.initial_delay_seconds
    }

    /// Longest backoff any failure starts.
    #[must_use]
    pub const fn max_delay_seconds(&self) -> u64 {
        self.max_delay_seconds
    }

    /// Backoff started when a failure brings the count inside the window to `failures`, or `None`
    /// below the threshold.
    #[must_use]
    pub fn delay_for(&self, failures: u32) -> Option<u64> {
        let doublings = failures.checked_sub(self.threshold)?;
        Some(
            1_u64
                .checked_shl(doublings)
                .and_then(|factor| self.initial_delay_seconds.checked_mul(factor))
                .map_or(self.max_delay_seconds, |delay| {
                    delay.min(self.max_delay_seconds)
                }),
        )
    }

    /// The first failure count whose delay reaches the cap; counting further changes nothing.
    fn saturating_count(&self) -> u32 {
        let mut count = self.threshold;
        while self
            .delay_for(count)
            .is_some_and(|delay| delay < self.max_delay_seconds)
        {
            count += 1;
        }
        count
    }
}

impl Default for LoginBackoffPolicy {
    /// 3 failures within 15 minutes, then 2, 4, 8, 16, 32 and 60 seconds.
    fn default() -> Self {
        Self {
            threshold: 3,
            window_seconds: 15 * 60,
            initial_delay_seconds: 2,
            max_delay_seconds: 60,
        }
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
/// [`LoginIdentifier`]: aster_forge_validation::login::LoginIdentifier
/// [`ExactIdentifier`]: crate::ExactIdentifier
#[derive(Clone, PartialEq, Eq)]
pub struct LoginBackoffKey {
    digest: String,
}

impl LoginBackoffKey {
    /// The bucket for `identifier` submitted from `source`.
    #[must_use]
    pub fn new<I: CredentialIdentifier>(identifier: &I, source: IpAddr) -> Self {
        let source = login_backoff_source(source);
        Self::from_parts(&identifier.bucket_material(), &source.to_string())
    }

    /// Hashes the identifier's bucket material and the source label. The material comes first
    /// and the label after the last newline, so no material/label pair can collide with another.
    /// A [`LoginIdentifier`]'s material is its canonical key (no newline, the digest input of
    /// earlier releases unchanged); an [`ExactIdentifier`]'s is `exact`, its namespace and its
    /// value on three lines, so the two kinds differ in their number of newlines.
    ///
    /// [`LoginIdentifier`]: aster_forge_validation::login::LoginIdentifier
    /// [`ExactIdentifier`]: crate::ExactIdentifier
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
#[must_use]
pub fn login_backoff_source(source: IpAddr) -> IpAddr {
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
#[derive(Clone)]
pub struct LoginBackoff {
    store: Option<Store>,
    policy: LoginBackoffPolicy,
    clock: Arc<dyn Clock>,
    /// Whether a clock before the Unix epoch was already reported: it repeats on every attempt,
    /// so it warns once per backoff (clones share it) and repeats at DEBUG.
    pre_epoch_warned: Arc<AtomicBool>,
}

#[derive(Clone)]
struct Store {
    cache: Arc<dyn CacheBackend>,
    namespace: Arc<str>,
}

impl LoginBackoff {
    /// An enabled backoff on `cache` under the `namespace` key prefix, using the system clock.
    #[must_use]
    pub fn new(
        cache: Arc<dyn CacheBackend>,
        namespace: impl Into<Arc<str>>,
        policy: LoginBackoffPolicy,
    ) -> Self {
        Self::with_clock(cache, namespace, policy, Arc::new(SystemClock))
    }

    /// A backoff that always allows and records nothing, for deployments with rate limiting off.
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            store: None,
            policy: LoginBackoffPolicy::default(),
            clock: Arc::new(SystemClock),
            pre_epoch_warned: Arc::default(),
        }
    }

    /// An enabled backoff reading `clock` instead of the system clock, for deterministic tests.
    #[must_use]
    pub fn with_clock(
        cache: Arc<dyn CacheBackend>,
        namespace: impl Into<Arc<str>>,
        policy: LoginBackoffPolicy,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            store: Some(Store {
                cache,
                namespace: namespace.into(),
            }),
            policy,
            clock,
            pre_epoch_warned: Arc::default(),
        }
    }

    /// Whether this backoff counts and blocks at all.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.store.is_some()
    }

    /// The policy in force.
    #[must_use]
    pub const fn policy(&self) -> &LoginBackoffPolicy {
        &self.policy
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
                retry_after_seconds: (blocked_until - now).min(self.policy.max_delay_seconds),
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
        let window = self.policy.window_seconds;
        let epoch = now / window;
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
            .min(self.policy.saturating_count());
        let Some(delay) = self.policy.delay_for(failures) else {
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
        let epoch = now / self.policy.window_seconds;
        let mut keys: Vec<String> = [epoch.checked_sub(1), Some(epoch), epoch.checked_add(1)]
            .into_iter()
            .flatten()
            .map(|counter_epoch| store.counter_key(key, counter_epoch))
            .collect();
        keys.push(store.deadline_key(key));
        store.cache.delete_many(&keys).await;
    }

    /// The store and the current time, or `None` when disabled. A clock before the Unix epoch
    /// fails open: the backoff is a throttle, and every other time-based check fails with it.
    fn store_and_now(&self) -> Option<(&Store, u64)> {
        let store = self.store.as_ref()?;
        // Whole seconds, rounded down: the backoff counts in seconds.
        let Some(now) = u64::try_from(self.clock.now().timestamp()).ok() else {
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
            .field("policy", &self.policy)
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
}

/// Parses a deadline written by [`LoginBackoff::record_failure`] (big-endian Unix seconds);
/// foreign or truncated values are ignored.
fn parse_deadline(value: &[u8]) -> Option<u64> {
    Some(u64::from_be_bytes(value.try_into().ok()?))
}

#[cfg(test)]
mod event_tests;

#[cfg(test)]
mod tests {
    use aster_forge_validation::login::LoginIdentifier;

    use super::*;

    fn ip(value: &str) -> IpAddr {
        value.parse().unwrap()
    }

    #[test]
    fn default_schedule_is_two_to_sixty_seconds_from_the_third_failure() {
        let policy = LoginBackoffPolicy::default();
        assert_eq!(
            (policy.threshold(), policy.window_seconds()),
            (3, 15 * 60),
            "3 failures within 15 minutes"
        );
        let delays: Vec<_> = (0..=10)
            .map(|failures| policy.delay_for(failures))
            .collect();
        assert_eq!(
            delays,
            [
                None,
                None,
                None,
                Some(2),
                Some(4),
                Some(8),
                Some(16),
                Some(32),
                Some(60),
                Some(60),
                Some(60),
            ]
        );
        // The cap boundary: one below, at and above the saturating count.
        assert_eq!(policy.saturating_count(), 8);
        assert_eq!(policy.delay_for(7), Some(32));
        assert_eq!(policy.delay_for(8), Some(60));
        assert_eq!(policy.delay_for(9), Some(60));
        assert_eq!(policy.delay_for(u32::MAX), Some(60));
    }

    /// Property loop over every valid threshold and doubling count, with caps on and between the
    /// powers of two: nothing below the threshold, the initial delay at it, each further failure
    /// doubling until the cap, never above the cap, and the cap reached exactly at the saturating
    /// count.
    #[test]
    fn delay_schedule_properties_hold_for_every_policy_shape() {
        for threshold in 1..=MAX_LOGIN_BACKOFF_THRESHOLD {
            for initial in [1_u64, 2, 3, 7, 60, 3_600] {
                for doublings in 0..=MAX_LOGIN_BACKOFF_DOUBLINGS {
                    let on_power = initial << doublings;
                    for max in [on_power, on_power.saturating_sub(1).max(initial)] {
                        if max > MAX_LOGIN_BACKOFF_SECONDS {
                            continue;
                        }
                        let policy = LoginBackoffPolicy::new(threshold, 900, initial, max).unwrap();
                        let context = format!("{threshold} {initial} {max}");
                        assert_eq!(policy.delay_for(threshold - 1), None, "{context}");
                        assert_eq!(policy.delay_for(threshold), Some(initial), "{context}");
                        let saturating = policy.saturating_count();
                        assert!(saturating >= threshold, "{context}");
                        assert!(
                            saturating <= threshold + MAX_LOGIN_BACKOFF_DOUBLINGS,
                            "{context}"
                        );
                        let mut previous = initial;
                        for failures in threshold + 1..=saturating + 3 {
                            let delay = policy.delay_for(failures).unwrap();
                            assert_eq!(delay, (previous * 2).min(max), "{context} {failures}");
                            assert!(delay <= max, "{context}");
                            assert_eq!(delay == max, failures >= saturating, "{context}");
                            previous = delay;
                        }
                        assert_eq!(policy.delay_for(u32::MAX), Some(max), "{context}");
                    }
                }
            }
        }
    }

    #[test]
    fn delay_never_wraps_for_large_initial_delays() {
        let policy = LoginBackoffPolicy::new(
            1,
            MAX_LOGIN_BACKOFF_SECONDS,
            MAX_LOGIN_BACKOFF_SECONDS / 2 + 1,
            MAX_LOGIN_BACKOFF_SECONDS,
        )
        .unwrap();
        assert_eq!(policy.delay_for(1), Some(MAX_LOGIN_BACKOFF_SECONDS / 2 + 1));
        assert_eq!(policy.delay_for(2), Some(MAX_LOGIN_BACKOFF_SECONDS));
        assert_eq!(policy.delay_for(200), Some(MAX_LOGIN_BACKOFF_SECONDS));
        assert_eq!(policy.delay_for(u32::MAX), Some(MAX_LOGIN_BACKOFF_SECONDS));
        assert_eq!(policy.saturating_count(), 2);
        let flat = LoginBackoffPolicy::new(1, 60, 5, 5).unwrap();
        assert_eq!(flat.saturating_count(), 1);
    }

    #[test]
    fn policy_validation_rejects_and_accepts_every_edge() {
        let max = MAX_LOGIN_BACKOFF_SECONDS;
        for (threshold, window, initial, cap) in [
            (0, 900, 2, 60),
            (MAX_LOGIN_BACKOFF_THRESHOLD + 1, 900, 2, 60),
            (u32::MAX, 900, 2, 60),
            (3, 0, 2, 60),
            (3, max + 1, 2, 60),
            (3, u64::MAX, 2, 60),
            (3, 900, 0, 60),
            (3, 900, 0, 0),
            (3, 900, 10, 9),
            (3, 900, 2, max + 1),
            (3, 900, 2, u64::MAX),
            (1, 900, u64::MAX, u64::MAX),
            (3, 900, 1, (1 << MAX_LOGIN_BACKOFF_DOUBLINGS) + 1),
            (1, max, 1, max),
        ] {
            assert_eq!(
                LoginBackoffPolicy::new(threshold, window, initial, cap),
                Err(AuthError::InvalidPolicy),
                "{threshold} {window} {initial} {cap}"
            );
        }
        for (threshold, window, initial, cap) in [
            (1, 1, 1, 1),
            (MAX_LOGIN_BACKOFF_THRESHOLD, 900, 2, 60),
            (3, max, 2, 60),
            (3, 900, max, max),
            (3, 1, max, max),
            (3, 900, 1, 1 << MAX_LOGIN_BACKOFF_DOUBLINGS),
            (3, 900, 60, 60),
        ] {
            let policy = LoginBackoffPolicy::new(threshold, window, initial, cap)
                .unwrap_or_else(|_| panic!("{threshold} {window} {initial} {cap}"));
            assert_eq!(
                (
                    policy.threshold(),
                    policy.window_seconds(),
                    policy.initial_delay_seconds(),
                    policy.max_delay_seconds()
                ),
                (threshold, window, initial, cap)
            );
        }
        let defaults = LoginBackoffPolicy::default();
        assert_eq!(LoginBackoffPolicy::new(3, 900, 2, 60), Ok(defaults));
    }

    #[test]
    fn sources_bucket_ipv6_by_slash_64_and_keep_ipv4_whole() {
        for (source, bucket) in [
            ("198.51.100.7", "198.51.100.7"),
            ("0.0.0.0", "0.0.0.0"),
            ("255.255.255.255", "255.255.255.255"),
            ("::ffff:198.51.100.7", "198.51.100.7"),
            ("2001:db8:1:2::1", "2001:db8:1:2::"),
            ("2001:db8:1:2:ffff:ffff:ffff:ffff", "2001:db8:1:2::"),
            ("2001:db8:1:2::", "2001:db8:1:2::"),
            ("::1", "::"),
            (
                "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
                "ffff:ffff:ffff:ffff::",
            ),
            // Only the mapped form is IPv4; the deprecated compatible form stays IPv6.
            ("::198.51.100.7", "::"),
        ] {
            assert_eq!(login_backoff_source(ip(source)), ip(bucket), "{source}");
        }
        assert_ne!(
            login_backoff_source(ip("2001:db8:1:2::1")),
            login_backoff_source(ip("2001:db8:1:3::1"))
        );
        assert_ne!(
            login_backoff_source(ip("198.51.100.7")),
            login_backoff_source(ip("198.51.100.8"))
        );
    }

    fn id(identifier: &str) -> LoginIdentifier {
        LoginIdentifier::parse(
            identifier,
            &aster_forge_validation::username::UsernamePolicy::ASCII_4_TO_16,
        )
        .unwrap()
    }

    /// The key is the canonical identifier hashed as given (#157): spellings that parse to one
    /// identifier share a bucket, distinct identifiers never do, and source grouping is
    /// unchanged.
    #[test]
    fn keys_are_the_canonical_identifier_and_bucket_sources() {
        let source = ip("198.51.100.7");
        for (left, right) in [
            ("Alice", "alice"),
            (" alice", "alice"),
            ("ALICE ", "alice"),
            ("Alice@Example.COM", "alice@example.com"),
            ("\u{C9}@x.com", "E\u{301}@x.com"),
            ("a@B\u{DC}CHER.de", "a@xn--bcher-kva.de"),
        ] {
            assert_eq!(
                LoginBackoffKey::new(&id(left), source),
                LoginBackoffKey::new(&id(right), source),
                "{left:?} and {right:?} are one identifier"
            );
        }
        for (left, right) in [
            ("alice", "bobby"),
            ("alice", "alice@example.com"),
            ("\u{E9}@x.com", "\u{C9}@x.com"),
            ("alice+tag@x.com", "alice@x.com"),
        ] {
            assert_ne!(
                LoginBackoffKey::new(&id(left), source),
                LoginBackoffKey::new(&id(right), source),
                "{left:?} and {right:?} are distinct identifiers"
            );
        }
        // Exactly SHA-256 over the canonical key, a newline and the source: nothing is trimmed
        // or folded inside the key itself.
        assert_eq!(
            LoginBackoffKey::new(&id(" Alice "), source).digest,
            aster_forge_crypto::sha256_hex(b"alice\n198.51.100.7")
        );
        assert_eq!(
            LoginBackoffKey::new(&id("\u{C9}@x.com"), source).digest,
            aster_forge_crypto::sha256_hex("\u{C9}@x.com\n198.51.100.7".as_bytes())
        );
        assert_eq!(
            LoginBackoffKey::new(&id("alice"), ip("::ffff:198.51.100.7")),
            LoginBackoffKey::new(&id("alice"), source)
        );
        assert_eq!(
            LoginBackoffKey::new(&id("alice"), ip("2001:db8::1")),
            LoginBackoffKey::new(&id("alice"), ip("2001:db8::2"))
        );
        assert_ne!(
            LoginBackoffKey::new(&id("alice"), ip("2001:db8::1")),
            LoginBackoffKey::new(&id("alice"), ip("2001:db8:0:1::1"))
        );
        assert_ne!(
            LoginBackoffKey::new(&id("alice"), source),
            LoginBackoffKey::new(&id("alice"), ip("198.51.100.8"))
        );
    }

    /// Exact identifiers (#379) are bucketed under a kind tag, their namespace and their value as
    /// given: no two spellings, namespaces or kinds share a bucket, and sources group as for login
    /// identifiers.
    #[test]
    fn exact_keys_are_the_namespace_and_the_value_as_given() {
        use aster_forge_utils::reverse_dns::ReverseDns;

        use crate::ExactIdentifier;

        const WEBDAV: ReverseDns = ReverseDns::new("com.example.drive.webdav");
        const SFTP: ReverseDns = ReverseDns::new("com.example.drive.sftp");
        let exact = |namespace: ReverseDns, value: &str| {
            LoginBackoffKey::new(
                &ExactIdentifier::new(namespace, value).unwrap(),
                ip("198.51.100.7"),
            )
        };
        assert_eq!(
            exact(WEBDAV, "My.Dav").digest,
            aster_forge_crypto::sha256_hex(
                b"exact\ncom.example.drive.webdav\nMy.Dav\n198.51.100.7"
            )
        );
        assert_eq!(exact(WEBDAV, "My.Dav"), exact(WEBDAV, "My.Dav"));
        for (left, right) in [
            ("My.Dav", "my.dav"),
            ("dav", " dav"),
            ("dav", "dav "),
            ("\u{C9}@x.com", "E\u{301}@x.com"),
        ] {
            assert_ne!(
                exact(WEBDAV, left),
                exact(WEBDAV, right),
                "{left:?} {right:?}"
            );
        }
        for value in ["dav", "My.Dav", "alice@example.com"] {
            assert_ne!(exact(WEBDAV, value), exact(SFTP, value), "{value:?}");
        }
        // A login identifier whose canonical key is the same text is another bucket.
        for value in ["alice", "alice@example.com", "exact"] {
            assert_ne!(
                exact(WEBDAV, value),
                LoginBackoffKey::new(&id(value), ip("198.51.100.7")),
                "{value:?}"
            );
        }
        let at = |source: &str| {
            LoginBackoffKey::new(&ExactIdentifier::new(WEBDAV, "My.Dav").unwrap(), ip(source))
        };
        assert_eq!(at("::ffff:198.51.100.7"), at("198.51.100.7"));
        assert_eq!(at("2001:db8::1"), at("2001:db8::2"));
        assert_ne!(at("2001:db8::1"), at("2001:db8:0:1::1"));
        assert_ne!(at("198.51.100.7"), at("198.51.100.8"));
        let debug = format!("{:?}", at("198.51.100.7"));
        assert!(!debug.contains("Dav") && !debug.contains("198.51") && !debug.contains("example"));
    }

    /// Spellings that do not parse never become a key: the caller has no identifier to pass.
    #[test]
    fn unparsable_identifiers_cannot_reach_a_key() {
        let policy = aster_forge_validation::username::UsernamePolicy::ASCII_4_TO_16;
        for raw in [
            "al",
            "al ice",
            "\u{FF41}lice@x.com",
            "alice\u{200B}",
            "a@b",
            "",
        ] {
            assert!(LoginIdentifier::parse(raw, &policy).is_err(), "{raw:?}");
        }
    }

    /// Values the backoff did not write (another writer sharing the namespace, a truncated value)
    /// are ignored: a foreign deadline is no backoff, foreign neighbour counters count nothing, and
    /// a counter the cache cannot increment fails open instead of guessing.
    #[tokio::test]
    async fn foreign_values_are_ignored() {
        let store = Store {
            cache: Arc::new(aster_forge_cache::MemoryCache::new(
                60,
                aster_forge_cache::CacheMetrics::disabled(),
            )),
            namespace: Arc::from("ns"),
        };
        let now = 1_800_000_000_u64;
        let guard = LoginBackoff::with_clock(
            Arc::clone(&store.cache),
            "ns",
            LoginBackoffPolicy::default(),
            Arc::new(aster_forge_utils::time::ManualClock::new(
                chrono::DateTime::from_timestamp(i64::try_from(now).unwrap(), 0).unwrap(),
            )),
        );
        let epoch = now / LoginBackoffPolicy::default().window_seconds();

        let alice = LoginBackoffKey::new(&id("alice"), ip("198.51.100.7"));
        for value in [vec![0xff; 9], vec![0xff; 7], Vec::new(), b"later".to_vec()] {
            store
                .cache
                .set_bytes(&store.deadline_key(&alice), value, None)
                .await;
            assert_eq!(guard.check(&alice).await, LoginBackoffDecision::Allowed);
        }
        for neighbour in [epoch - 1, epoch + 1] {
            store
                .cache
                .set_bytes(
                    &store.counter_key(&alice, neighbour),
                    b"many".to_vec(),
                    None,
                )
                .await;
        }
        assert_eq!(
            guard.record_failure(&alice).await,
            LoginBackoffDecision::Allowed
        );
        assert_eq!(
            guard.record_failure(&alice).await,
            LoginBackoffDecision::Allowed
        );
        assert_eq!(
            guard.record_failure(&alice).await,
            LoginBackoffDecision::Backoff {
                retry_after_seconds: 2
            },
            "only this backoff's own counter counts"
        );

        let bob = LoginBackoffKey::new(&id("bobby"), ip("198.51.100.7"));
        store
            .cache
            .set_bytes(&store.counter_key(&bob, epoch), b"many".to_vec(), None)
            .await;
        for _ in 0..5 {
            assert_eq!(
                guard.record_failure(&bob).await,
                LoginBackoffDecision::Allowed
            );
        }
        assert_eq!(guard.check(&bob).await, LoginBackoffDecision::Allowed);
    }

    #[test]
    fn key_debug_and_cache_keys_hide_identifier_and_source() {
        let key = LoginBackoffKey::new(&id("alice@example.com"), "198.51.100.7".parse().unwrap());
        let debug = format!("{key:?}");
        assert!(!debug.contains("alice") && !debug.contains("198.51"));
        let store = Store {
            cache: Arc::new(aster_forge_cache::MemoryCache::new(
                60,
                aster_forge_cache::CacheMetrics::disabled(),
            )),
            namespace: Arc::from("ns"),
        };
        for cache_key in [store.counter_key(&key, 1), store.deadline_key(&key)] {
            assert!(cache_key.starts_with("ns:"));
            assert!(!cache_key.contains("alice") && !cache_key.contains("198.51"));
        }
        assert_ne!(store.counter_key(&key, 1), store.counter_key(&key, 2));
    }
}
