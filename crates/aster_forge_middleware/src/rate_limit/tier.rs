//! Rate-limit tiers: one limit, enforced in process or across the deployment depending on the
//! cache the product constructed.

use std::borrow::Cow;
use std::hash::Hash;
use std::net::IpAddr;
use std::time::Duration;

use aster_forge_cache::{
    CacheScope, GcraDecision, GcraError, GcraFallback, GcraLimitConfig, GcraLimiter, GcraSource,
};
use aster_forge_logging::FailureEdge;
use aster_forge_utils::reverse_dns::ReverseDns;
use governor::clock::Clock;

use super::metrics::{RateLimitEvent, RateLimitMetrics, RateLimitOutcome, RateLimitSource};
use super::{RateLimitRejection, RateLimitRejectionReason, SweepingKeyedLimiter, rate_limit_quota};

/// One rate-limit tier as the product configures it: an id, the limit, what happens while the
/// shared store is unavailable, and where its decisions are counted.
///
/// - `id` names the tier's buckets on a shared cache, in every instance: two tiers with the same
///   id share their buckets, so give each tier its own (`com.example.product.rate-limit.auth`).
///   It is also the `tier` label of the metrics and the `rate_limit_tier` log field.
/// - `limit` is the tier's `[rate_limit]` entry.
/// - `fallback` applies only on a shared cache, while Redis is unavailable. Forge has no default:
///   the product picks. [`GcraFallback::Local`] keeps it available (each instance decides with its
///   own bucket, so `N` instances admit up to `N × burst` at once); [`GcraFallback::Refuse`] is
///   strict (every request gets a 429 until Redis is back). A Redis outage is an extreme case, so
///   products that put availability first, as Drive and Ygg do, pass `Local`.
/// - `metrics` receives every decision ([`RateLimitMetrics::disabled`] to count nothing).
///
/// A tier is built from the product's [`GcraLimiter`], which holds the cache. The mode follows
/// [`GcraLimiter::scope`], the scope of the cache actually constructed:
///
/// - [`CacheScope::Process`] (the memory cache, including a Redis configuration that fell back to
///   memory at startup): `governor`'s in-process keyed limiter, exactly as before. Every instance
///   enforces the limit on its own.
/// - [`CacheScope::Shared`] (Redis): one acquisition of the cache's GCRA per request, with no
///   local pre-check, so the limit holds once across every instance. While Redis is unavailable
///   the tier's [`GcraFallback`] decides.
///
/// Both modes run the same algorithm ("leaky bucket as a meter") on the same
/// [`GcraLimitConfig`], so a tier means the same in both.
#[derive(Debug, Clone)]
pub struct RateLimitTier {
    id: ReverseDns,
    limit: GcraLimitConfig,
    fallback: GcraFallback,
    metrics: RateLimitMetrics,
}

impl RateLimitTier {
    /// A tier; see the type's documentation for each argument.
    #[must_use]
    pub const fn new(
        id: ReverseDns,
        limit: GcraLimitConfig,
        fallback: GcraFallback,
        metrics: RateLimitMetrics,
    ) -> Self {
        Self {
            id,
            limit,
            fallback,
            metrics,
        }
    }

    /// The tier's id.
    #[must_use]
    pub const fn id(&self) -> &ReverseDns {
        &self.id
    }

    /// The tier's limit.
    #[must_use]
    pub const fn limit(&self) -> GcraLimitConfig {
        self.limit
    }

    /// What the tier does while the shared store is unavailable.
    #[must_use]
    pub const fn fallback(&self) -> GcraFallback {
        self.fallback
    }

    fn record(&self, outcome: RateLimitOutcome, source: RateLimitSource) {
        self.metrics
            .record(RateLimitEvent::new(&self.id, outcome, source));
    }
}

/// A rate-limit key with an identity that is the same in every instance.
///
/// The in-process limiter compares keys with `Eq`; on a shared cache a key is its
/// [`identity`](Self::identity) bytes, hashed with SHA-256 before they reach the cache, so no
/// client address or product identifier is stored in clear text. Equal keys must have equal
/// identities and distinct keys distinct ones.
pub trait RateLimitKey: Hash + Eq + Clone + Send + Sync + 'static {
    /// The key's bytes, the same in every instance and for every equal key.
    fn identity(&self) -> Cow<'_, [u8]>;
}

impl RateLimitKey for IpAddr {
    /// A family tag (`4` or `6`) and the address octets: an IPv4 address and its IPv4-mapped IPv6
    /// form stay distinct keys, as they are for `Eq`.
    fn identity(&self) -> Cow<'_, [u8]> {
        let mut bytes = Vec::with_capacity(17);
        match self {
            Self::V4(address) => {
                bytes.push(4);
                bytes.extend_from_slice(&address.octets());
            }
            Self::V6(address) => {
                bytes.push(6);
                bytes.extend_from_slice(&address.octets());
            }
        }
        Cow::Owned(bytes)
    }
}

impl RateLimitKey for String {
    fn identity(&self) -> Cow<'_, [u8]> {
        Cow::Borrowed(self.as_bytes())
    }
}

/// One tier's limiter in the mode its cache selects.
pub(crate) struct TierLimiter<K: RateLimitKey, C: Clock> {
    tier: RateLimitTier,
    mode: Mode<K, C>,
}

enum Mode<K: RateLimitKey, C: Clock> {
    Process(SweepingKeyedLimiter<K, C>),
    Shared {
        limiter: GcraLimiter,
        /// Whether the shared store is failing to decide for this tier: a fallback or a refusal
        /// repeats per request, so the first of a run warns, the repeats are DEBUG and the first
        /// decision of the shared store again is INFO (P3).
        store: FailureEdge,
    },
}

impl<K: RateLimitKey, C: Clock> TierLimiter<K, C> {
    /// The tier on `limiter`'s cache. `clock` drives the in-process limiter; the shared mode
    /// reads time where the cache decides (the Redis server, or `limiter`'s clock in the local
    /// fallback). Logs the chosen mode once at INFO.
    pub(crate) fn new(limiter: &GcraLimiter, tier: RateLimitTier, clock: C) -> Self {
        let scope = limiter.scope();
        aster_forge_logging::info!(
            rate_limit_tier = %tier.id,
            backend = limiter.backend_name(),
            scope = scope.as_str(),
            fallback = fallback_str(tier.fallback),
            "rate limit tier ready"
        );
        let mode = match scope {
            CacheScope::Process => Mode::Process(SweepingKeyedLimiter::new(
                rate_limit_quota(tier.limit),
                clock,
            )),
            CacheScope::Shared => Mode::Shared {
                limiter: limiter.clone(),
                store: FailureEdge::new(),
            },
        };
        Self { tier, mode }
    }

    /// Takes one attempt for `key`: `Err` with the retry delay when the request must get a 429.
    #[expect(
        clippy::future_not_send,
        reason = "generic over the clock `C`: the future is `Send` exactly when `C` is `Send + \
                  Sync`, as every real clock is"
    )]
    pub(crate) async fn check(&self, key: &K) -> Result<(), RateLimitRejection> {
        match &self.mode {
            Mode::Process(limiter) => {
                let result = limiter.check(key);
                let outcome = if result.is_ok() {
                    RateLimitOutcome::Admitted
                } else {
                    RateLimitOutcome::Limited
                };
                self.tier.record(outcome, RateLimitSource::Process);
                result
            }
            Mode::Shared { limiter, store } => self.check_shared(limiter, store, key).await,
        }
    }

    #[expect(
        clippy::future_not_send,
        reason = "generic over the clock `C`: the future is `Send` exactly when `C` is `Send + \
                  Sync`, as every real clock is"
    )]
    async fn check_shared(
        &self,
        limiter: &GcraLimiter,
        store: &FailureEdge,
        key: &K,
    ) -> Result<(), RateLimitRejection> {
        let bucket = shared_bucket(&self.tier.id, key);
        let outcome = match limiter
            .acquire(&bucket, self.tier.limit, self.tier.fallback)
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                self.store_gave_no_decision(store, error);
                self.tier
                    .record(RateLimitOutcome::Refused, RateLimitSource::Shared);
                return Err(refuse(RateLimitRejectionReason::NoDecision, self.period()));
            }
        };
        let source = match outcome.source() {
            GcraSource::Backend => {
                if store.recovered() == aster_forge_logging::Recovery::RunEnded {
                    aster_forge_logging::info!(
                        rate_limit_tier = %self.tier.id,
                        "rate limit tier decides on the shared store again"
                    );
                }
                RateLimitSource::Shared
            }
            GcraSource::LocalFallback => {
                if store.failed() == aster_forge_logging::FailureRun::Started {
                    aster_forge_logging::warn!(
                        rate_limit_tier = %self.tier.id,
                        fallback = "local",
                        "shared rate limit store unavailable; the tier decides with this \
                         instance's local bucket"
                    );
                } else {
                    aster_forge_logging::debug!(
                        rate_limit_tier = %self.tier.id,
                        fallback = "local",
                        "shared rate limit store still unavailable; deciding locally"
                    );
                }
                RateLimitSource::LocalFallback
            }
        };
        match outcome.decision() {
            GcraDecision::Allowed { .. } => {
                self.tier.record(RateLimitOutcome::Admitted, source);
                Ok(())
            }
            GcraDecision::Limited { retry_after } => {
                self.tier.record(RateLimitOutcome::Limited, source);
                Err(refuse(
                    RateLimitRejectionReason::QuotaExhausted,
                    retry_after,
                ))
            }
            // The local fallback's bucket map is full (logged and counted by the cache).
            GcraDecision::Refused { .. } => {
                self.tier.record(RateLimitOutcome::Refused, source);
                Err(refuse(RateLimitRejectionReason::NoDecision, self.period()))
            }
        }
    }

    /// Logs a missing decision, edge-triggered per tier: `Unavailable` under
    /// [`GcraFallback::Refuse`], or an error that is not an outage.
    fn store_gave_no_decision(&self, store: &FailureEdge, error: GcraError) {
        let error = &error as &dyn std::error::Error;
        if store.failed() == aster_forge_logging::FailureRun::Started {
            aster_forge_logging::warn!(
                rate_limit_tier = %self.tier.id,
                fallback = fallback_str(self.tier.fallback),
                error,
                "shared rate limit store gave no decision; the tier refuses requests"
            );
        } else {
            aster_forge_logging::debug!(
                rate_limit_tier = %self.tier.id,
                fallback = fallback_str(self.tier.fallback),
                error,
                "shared rate limit store still gives no decision; refusing"
            );
        }
    }

    /// The retry delay of a refusal without a quota decision: one period.
    fn period(&self) -> Duration {
        Duration::from_secs(self.tier.limit.seconds_per_request().get())
    }

    /// Removes expired in-process buckets now. A shared cache expires its buckets itself, so
    /// this does nothing there.
    pub(crate) fn retain_recent(&self) {
        if let Mode::Process(limiter) = &self.mode {
            limiter.retain_recent();
        }
    }
}

/// The shared cache's bucket for `key` in tier `id`: the tier id, then the SHA-256 of the key's
/// identity in hex. At most 128 + 1 + 64 bytes, far below the cache's key limit.
fn shared_bucket<K: RateLimitKey>(id: &ReverseDns, key: &K) -> String {
    format!("{id}/{}", aster_forge_crypto::sha256_hex(&key.identity()))
}

/// Logs a refusal at DEBUG, with the reason and the wait but never the key, and rounds the wait
/// up to whole seconds.
pub(super) fn refuse(reason: RateLimitRejectionReason, wait: Duration) -> RateLimitRejection {
    aster_forge_logging::debug!(
        reason = reason.as_str(),
        retry_after_ms = aster_forge_utils::numbers::duration_to_u64_millis_saturating(wait),
        "rate limit refused the request"
    );
    RateLimitRejection::new(super::ceil_retry_after(wait), reason)
}

const fn fallback_str(fallback: GcraFallback) -> &'static str {
    match fallback {
        GcraFallback::Local => "local",
        GcraFallback::Refuse => "refuse",
    }
}

#[cfg(test)]
pub(crate) mod tests;
