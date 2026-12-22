//! Framework-neutral rate-limit tiers, governor quotas and normalized keyed rate limiting.
//!
//! Every limiter is built from a
//! [`RateLimitTier`] and the product's
//! [`GcraLimiter`], and runs in the mode the constructed cache
//! selects: in process with `governor` on a memory cache, or once across the deployment on the
//! cache's GCRA when the cache is shared (Redis).
//!
//! Every in-process keyed limiter cleans up after itself: the request path
//! runs an amortized sweep of expired buckets at most once per sweep interval
//! (see [`sweep_interval`]), so
//! attacker-controlled keys such as client IPs or usernames cannot grow memory
//! without bound and products do not need a maintenance task. `retain_recent()` stays available for explicit control.
//! A shared cache bounds its buckets itself (each expires once it would be full again).
use aster_forge_cache::{GcraLimitConfig, GcraLimiter};
use governor::clock::{Clock, DefaultClock, QuantaInstant, Reference};
use governor::middleware::NoOpMiddleware;
use governor::state::keyed::DefaultKeyedStateStore;
use governor::{NotUntil, Quota, RateLimiter};
use std::hash::Hash;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

mod metrics;
mod tier;

/// The rate-limit fixtures every test module of the crate uses, imported by path.
#[cfg(test)]
pub(crate) mod fixtures {
    pub(crate) use super::tier::tests::{memory_limiter, tier};
}

#[cfg(feature = "metrics")]
pub use metrics::RateLimitClientMetrics;
pub use metrics::{
    RateLimitEvent, RateLimitMetrics, RateLimitMetricsRecorder, RateLimitOutcome, RateLimitSource,
};
pub(crate) use tier::TierLimiter;
pub use tier::{RateLimitKey, RateLimitTier};

#[cfg(feature = "actix")]
pub mod actix;
#[cfg(feature = "axum")]
pub mod axum;

/// Lower bound for the automatic sweep interval.
///
/// Quotas built from whole seconds never go below it; it only stops a
/// sub-second quota from scanning the whole key map on every request.
pub const MIN_SWEEP_INTERVAL: Duration = Duration::from_secs(1);

/// Returns how often a limiter built from `quota` sweeps its expired buckets.
///
/// The interval is the quota's replenish period (one cell), floored at
/// [`MIN_SWEEP_INTERVAL`]. Governor drops a bucket once it has been idle for
/// one period past its theoretical arrival time, so a key used once becomes
/// removable two periods after that request and a key that spent its whole
/// burst `burst + 1` periods after its last request. A bucket is therefore
/// retained at most until that expiry plus one sweep interval: for quotas of
/// one second or longer the map holds roughly the single-use keys seen in the
/// last two or three periods, while for sub-second quotas the one-second floor
/// dominates and the map holds the keys seen in about the last second. Each
/// sweep visits every tracked key once, so in steady state the amortized cost
/// stays a few entries per request.
#[must_use]
pub fn sweep_interval(quota: Quota) -> Duration {
    quota.replenish_interval().max(MIN_SWEEP_INTERVAL)
}

/// Governor keyed limiter that sweeps its own expired buckets on the check path.
///
/// The last sweep time lives in an atomic as nanoseconds since construction on
/// the limiter's own clock. When a check observes that at least the sweep
/// interval has passed, callers race a compare-exchange and only the winner
/// runs [`RateLimiter::retain_recent`]; everyone else proceeds without waiting.
/// No runtime, thread or task is involved.
///
/// There is no hard cap on tracked keys. Governor's `DashMap` store has no
/// capacity or eviction API, counting keys means taking every shard lock on
/// every request, and choosing what an over-capacity limiter does (admit new
/// keys untracked, which lets a key rotator bypass the limit, or reject them,
/// which locks out legitimate new clients) is a product availability decision.
/// The sweep already bounds the map by the distinct keys seen within a few
/// quota periods, which is proportional to the request rate the server accepts.
pub(crate) struct SweepingKeyedLimiter<K: Hash + Eq + Clone, C: Clock = DefaultClock> {
    limiter: RateLimiter<K, DefaultKeyedStateStore<K>, C, NoOpMiddleware<C::Instant>>,
    origin: C::Instant,
    sweep_interval_nanos: u64,
    last_sweep_nanos: AtomicU64,
}

impl<K: Hash + Eq + Clone, C: Clock> SweepingKeyedLimiter<K, C> {
    pub(crate) fn new(quota: Quota, clock: C) -> Self {
        let origin = clock.now();
        Self {
            sweep_interval_nanos: duration_nanos(sweep_interval(quota)),
            limiter: RateLimiter::new(quota, DefaultKeyedStateStore::default(), clock),
            origin,
            last_sweep_nanos: AtomicU64::new(0),
        }
    }

    /// Checks one cell for `key`, sweeping expired buckets first when the interval has passed.
    ///
    /// A refusal is logged at DEBUG with the wait, never the key: keys are client IPs and
    /// product identifiers.
    pub(crate) fn check(&self, key: &K) -> Result<(), RateLimitRejection> {
        self.sweep_if_due();
        self.limiter.check_key(key).map_err(|not_until| {
            tier::refuse(
                RateLimitRejectionReason::QuotaExhausted,
                not_until.wait_time_from(self.limiter.clock().now()),
            )
        })
    }

    /// Removes expired buckets now, independent of the automatic sweep schedule.
    pub(crate) fn retain_recent(&self) {
        self.sweep(SweepTrigger::Explicit);
    }

    /// Removes expired buckets and reports the sweep at TRACE with how many keys it kept: the
    /// limiter's memory, which no other signal shows (a key never appears in the event).
    fn sweep(&self, trigger: SweepTrigger) {
        self.limiter.retain_recent();
        aster_forge_logging::trace!(
            trigger = trigger.as_str(),
            tracked_keys = self.limiter.len(),
            "rate limit buckets swept"
        );
    }

    fn sweep_if_due(&self) {
        let now = self
            .limiter
            .clock()
            .now()
            .duration_since(self.origin)
            .as_u64();
        let last = self.last_sweep_nanos.load(Ordering::Acquire);
        if now.saturating_sub(last) < self.sweep_interval_nanos {
            return;
        }
        // The stored time only moves forward: a stale caller either reloads the
        // winner's time (and sees the interval has not passed) or loses the race.
        if self
            .last_sweep_nanos
            .compare_exchange(last, now, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.sweep(SweepTrigger::Interval);
        }
    }
}

/// What ran a sweep, for its TRACE event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SweepTrigger {
    /// A check found the sweep interval passed.
    Interval,
    /// The product called `retain_recent`.
    Explicit,
}

impl SweepTrigger {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Interval => "interval",
            Self::Explicit => "explicit",
        }
    }
}

fn duration_nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

/// Returns the retry delay in whole seconds for a governor rejection.
///
/// Sub-second waits round up to one second so clients never see a zero delay
/// that invites an immediate retry.
#[must_use]
pub fn retry_after_seconds(not_until: &NotUntil<QuantaInstant>) -> u64 {
    retry_after_on_clock(not_until, &DefaultClock::default())
}

fn retry_after_on_clock<C: Clock>(not_until: &NotUntil<C::Instant>, clock: &C) -> u64 {
    ceil_retry_after(not_until.wait_time_from(clock.now()))
}

fn ceil_retry_after(delay: Duration) -> u64 {
    delay
        .as_secs()
        .saturating_add(u64::from(delay.subsec_nanos() > 0))
        .max(1)
}

/// Whether a rate limiter checks requests, as the product's configuration says (its `enabled`
/// toggle stays a `bool` in TOML; the product maps it once).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitEnforcement {
    /// Requests are checked against the tier.
    Enforced,
    /// Every request passes; the key or peer is not even resolved.
    Disabled,
}

/// A keyed string rate limiter with product-neutral key normalization.
///
/// The limiter trims surrounding whitespace and lowercases ASCII letters (`A`–`Z`) before
/// checking the quota (`to_ascii_lowercase`). Non-ASCII case variants (fullwidth letters,
/// Turkish `ı`/`İ`, `ß`) are distinct keys. This suits usernames, email addresses, provider IDs,
/// and similar business-unique identifiers where accidental ASCII case differences should not
/// bypass a rate limit. Deliberate key rotation through non-ASCII variants is outside this
/// normalization: a product that keys on an identity must canonicalize it at its identity layer
/// (for example `aster_forge_validation`'s `NormalizedEmail` / `Username` and the uniqueness
/// constraint) before passing it here. Clones share the same buckets, and expired buckets are
/// swept automatically on the check path.
pub struct NormalizedStringRateLimiter<C: Clock = DefaultClock> {
    enforcement: RateLimitEnforcement,
    limiter: Arc<TierLimiter<String, C>>,
}

impl<C: Clock> Clone for NormalizedStringRateLimiter<C> {
    fn clone(&self) -> Self {
        Self {
            enforcement: self.enforcement,
            limiter: Arc::clone(&self.limiter),
        }
    }
}

impl NormalizedStringRateLimiter<DefaultClock> {
    /// Builds the limiter of `tier` on the product's GCRA `limiter`, in the mode its cache
    /// selects (see [`RateLimitTier`]); [`RateLimitEnforcement::Disabled`] lets every request
    /// through.
    #[must_use]
    pub fn new(
        enforcement: RateLimitEnforcement,
        limiter: &GcraLimiter,
        tier: RateLimitTier,
    ) -> Self {
        Self::with_clock(enforcement, limiter, tier, DefaultClock::default())
    }
}

impl<C: Clock> NormalizedStringRateLimiter<C> {
    /// Builds the limiter with the in-process mode on an explicitly supplied clock, for
    /// deterministic tests or products with a deliberate custom clock source.
    #[must_use]
    pub fn with_clock(
        enforcement: RateLimitEnforcement,
        limiter: &GcraLimiter,
        tier: RateLimitTier,
        clock: C,
    ) -> Self {
        Self {
            enforcement,
            limiter: Arc::new(TierLimiter::new(limiter, tier, clock)),
        }
    }

    /// Whether checks are enabled. Disabled transport adapters bypass key extraction too.
    #[must_use]
    pub const fn enabled(&self) -> bool {
        matches!(self.enforcement, RateLimitEnforcement::Enforced)
    }

    /// Removes expired buckets immediately.
    ///
    /// Products do not need to call this: checks already sweep expired buckets
    /// once per [`sweep_interval`]. It remains for explicit control, such as
    /// trimming memory after a known burst of one-off keys.
    pub fn retain_recent(&self) {
        self.limiter.retain_recent();
    }

    /// Checks a raw key after trimming whitespace and lowercasing ASCII letters
    /// (`to_ascii_lowercase`): `Some` with the retry delay when the request must be refused.
    /// Non-ASCII case variants are distinct keys; see [`NormalizedStringRateLimiter`] for the
    /// canonicalization boundary.
    #[expect(
        clippy::future_not_send,
        reason = "generic over the clock `C`: the future is `Send` exactly when `C` is `Send + \
                  Sync`, as every real clock is"
    )]
    pub async fn check(&self, raw_key: &str) -> Option<RateLimitRejection> {
        if self.enforcement == RateLimitEnforcement::Disabled {
            return None;
        }

        let key = raw_key.trim().to_ascii_lowercase();
        self.limiter.check(&key).await.err()
    }
}

/// Why a transport refused a request before any quota check, for its DEBUG event.
#[cfg(any(feature = "actix", feature = "axum"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RateLimitRefusal {
    /// The product's key extraction refused the request before any quota check.
    KeyUnavailable,
}

#[cfg(any(feature = "actix", feature = "axum"))]
impl RateLimitRefusal {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::KeyUnavailable => "key_unavailable",
        }
    }
}

/// Why a tier refused a request, so a product can tell a spent quota from a missing decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitRejectionReason {
    /// The key's quota is spent until the retry delay passes.
    QuotaExhausted,
    /// The shared store gave no quota decision (see [`RateLimitOutcome::Refused`]): it was
    /// unavailable under [`GcraFallback::Refuse`](aster_forge_cache::GcraFallback::Refuse), it
    /// answered with an error, or the local fallback's bucket map was full. The retry delay is
    /// one period. A product that wants a 5xx instead of the 429 maps this reason.
    NoDecision,
}

impl RateLimitRejectionReason {
    /// The reason as a static `snake_case` string, for the `reason` log field.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::QuotaExhausted => "quota_exhausted",
            Self::NoDecision => "no_decision",
        }
    }
}

/// Product-neutral rate-limit rejection metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitRejection {
    retry_after_seconds: u64,
    reason: RateLimitRejectionReason,
}

impl RateLimitRejection {
    const fn new(retry_after_seconds: u64, reason: RateLimitRejectionReason) -> Self {
        Self {
            retry_after_seconds,
            reason,
        }
    }

    /// Returns how many seconds clients should wait before retrying.
    #[must_use]
    pub const fn retry_after_seconds(self) -> u64 {
        self.retry_after_seconds
    }

    /// Why the request was refused.
    #[must_use]
    pub const fn reason(self) -> RateLimitRejectionReason {
        self.reason
    }
}

/// Builds a governor quota from a configured limit: a burst of `burst_size`, then one more
/// every `seconds_per_request`. The same [`GcraLimitConfig`] drives the cache's shared GCRA
/// limits, so a product configures each tier once.
///
/// # Panics
/// Panics only if governor rejects a non-zero period.
#[expect(clippy::expect_used, reason = "NonZeroU64 creates a non-zero duration")]
#[must_use]
pub fn rate_limit_quota(limit: GcraLimitConfig) -> Quota {
    Quota::with_period(Duration::from_secs(limit.seconds_per_request().get()))
        .expect("non-zero period")
        .allow_burst(limit.burst_size())
}

#[cfg(test)]
pub(crate) mod sweep_probe;
#[cfg(test)]
mod tests;
