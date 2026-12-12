//! GCRA ("leaky bucket as a meter") budgets.

use std::num::{NonZeroU32, NonZeroUsize};
use std::time::Duration;

#[cfg(feature = "memory")]
use aster_forge_utils::time::TimeSource;
#[cfg(feature = "memory")]
use chrono::{DateTime, Utc};

/// [`MAX_GCRA_SPAN`] in microseconds.
const MAX_GCRA_SPAN_MICROS: u64 = 100 * 365 * 24 * 60 * 60 * 1_000_000;

/// Longest span a [`GcraLimit`] may cover: `burst × period` is at most 100 years (of 365 days).
pub const MAX_GCRA_SPAN: Duration = Duration::from_micros(MAX_GCRA_SPAN_MICROS);

/// Longest GCRA key accepted, in bytes. Products pass hashed keys; the cap bounds the memory
/// each bucket can hold.
pub const MAX_GCRA_KEY_BYTES: usize = 512;

/// Default number of live buckets one memory store keeps (`with_gcra_capacity` changes it).
pub const DEFAULT_GCRA_BUCKET_CAPACITY: NonZeroUsize = match NonZeroUsize::new(1 << 18) {
    Some(capacity) => capacity,
    None => NonZeroUsize::MIN,
};

#[cfg(feature = "memory")]
/// Latest `now` accepted, in microseconds since the Unix epoch (2^52 µs, about the year 2112).
/// Together with [`MAX_GCRA_SPAN`] it keeps every value below 2^53.
pub(crate) const MAX_GCRA_NOW_MICROS: u64 = 1 << 52;

#[cfg(feature = "memory")]
/// Largest stored TAT accepted: the largest integer a double represents exactly (2^53 − 1).
pub(crate) const MAX_GCRA_TAT_MICROS: u64 = (1 << 53) - 1;

/// A validated GCRA limit: a burst of `burst` attempts, then one every `period`.
///
/// A bucket admits a burst of `B` attempts, then one more every period `T`: over any interval of
/// length `t`, at most `B + t/T` attempts are admitted, with no window-boundary exception. Each
/// bucket holds one value, the theoretical arrival time (TAT), in whole microseconds since the
/// Unix epoch.
///
/// GCRA state is its own namespace on every backend: no byte-API key can name it (see
/// [`CacheBackend::gcra_acquire`](crate::CacheBackend::gcra_acquire)).
///
/// All arithmetic is in whole microseconds and stays below 2^53, so the Redis Lua script (whose
/// numbers are doubles) computes exactly what the memory backend computes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GcraLimit {
    period_micros: u64,
    burst: NonZeroU32,
}

/// Why a [`GcraLimit`] was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum GcraLimitError {
    /// The period is shorter than one microsecond.
    #[error("GCRA period must be at least one microsecond")]
    PeriodTooShort,
    /// The period is not a whole number of microseconds, the resolution of every backend.
    #[error("GCRA period must be a whole number of microseconds")]
    PeriodNotWholeMicroseconds,
    /// `burst × period` exceeds [`MAX_GCRA_SPAN`].
    #[error("GCRA burst × period must not exceed 100 years")]
    SpanTooLong,
}

impl GcraLimit {
    /// A limit admitting `burst` attempts at once, then one more every `period`. Build limits
    /// at startup, so an invalid one refuses to start.
    ///
    /// # Errors
    ///
    /// Returns a [`GcraLimitError`] when the period is below one microsecond or not a whole
    /// number of microseconds, or `burst × period` exceeds [`MAX_GCRA_SPAN`].
    pub const fn new(period: Duration, burst: NonZeroU32) -> Result<Self, GcraLimitError> {
        if !period.subsec_nanos().is_multiple_of(1_000) {
            return Err(GcraLimitError::PeriodNotWholeMicroseconds);
        }
        let Some(whole_seconds) = period.as_secs().checked_mul(1_000_000) else {
            return Err(GcraLimitError::SpanTooLong);
        };
        let Some(period_micros) = whole_seconds.checked_add(period.subsec_micros() as u64) else {
            return Err(GcraLimitError::SpanTooLong);
        };
        if period_micros == 0 {
            return Err(GcraLimitError::PeriodTooShort);
        }
        match period_micros.checked_mul(burst.get() as u64) {
            Some(span) if span <= MAX_GCRA_SPAN_MICROS => Ok(Self {
                period_micros,
                burst,
            }),
            _ => Err(GcraLimitError::SpanTooLong),
        }
    }

    /// The interval `T` between attempts once the burst is spent.
    #[must_use]
    pub const fn period(&self) -> Duration {
        Duration::from_micros(self.period_micros)
    }

    /// The burst `B`: attempts admitted at once by a full bucket.
    #[must_use]
    pub const fn burst(&self) -> NonZeroU32 {
        self.burst
    }

    #[cfg(feature = "memory")]
    pub(crate) const fn period_micros(&self) -> u64 {
        self.period_micros
    }
}

/// What a backend with a shared store (Redis) does when that store is unavailable: the circuit
/// is open, the connection failed or timed out, or the server is in a transient state. Every
/// call names it, so the behaviour during an outage is visible at the call site. A deterministic
/// command error is not an outage and never falls back ([`GcraError::CommandFailed`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GcraFallback {
    /// Decide with this instance's local bucket, reported as [`GcraSource::LocalFallback`]. The
    /// recommended choice: a running system degrades instead of refusing. While the shared store
    /// is unavailable each instance keeps its own bucket, so attempts spread over `N` instances
    /// get up to `N × B` at once and `N × (B + t/T)` over an interval `t`.
    Local,
    /// Return [`GcraError::Unavailable`]. For the rare budget that must never exceed its
    /// cross-instance limit; state the reason at the call site.
    Refuse,
}

/// Why an attempt was refused without being rate-limited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum GcraRefusal {
    /// The bucket map is full of live buckets, so a new bucket cannot start. Buckets are never
    /// evicted (that would hand out a fresh budget), so a flood of distinct keys can fill the
    /// map; the refusal is logged and counted.
    CapacityExhausted,
}

/// The decision of one [`gcra_acquire`](crate::CacheBackend::gcra_acquire).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GcraDecision {
    /// Admitted; the bucket recorded it.
    Allowed {
        /// Attempts still admissible right now without waiting (`0..B`).
        remaining: u32,
    },
    /// Rate-limited; nothing was recorded, so a limited attempt costs no budget.
    Limited {
        /// Time until the next attempt is admitted; never zero, rounded up to a whole
        /// microsecond, and at most one period. A wall clock that stepped back makes the bucket
        /// refuse for longer than this hint says; the hint is clamped, not the refusal.
        retry_after: Duration,
    },
    /// Not admitted for another reason; nothing was recorded.
    Refused {
        /// Why.
        reason: GcraRefusal,
    },
}

/// Which store made a [`GcraDecision`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GcraSource {
    /// The backend's own store (Redis, or the memory backend's bucket map).
    Backend,
    /// The shared store was unavailable and this instance's local bucket decided
    /// ([`GcraFallback::Local`]).
    LocalFallback,
}

impl GcraSource {
    /// The source as a static `snake_case` string, for the `source` log field.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Backend => "backend",
            Self::LocalFallback => "local_fallback",
        }
    }
}

/// A [`GcraDecision`] and the store that made it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct GcraOutcome {
    decision: GcraDecision,
    source: GcraSource,
}

impl GcraOutcome {
    /// An outcome, for [`CacheBackend`](crate::CacheBackend) implementations outside this crate.
    pub const fn new(decision: GcraDecision, source: GcraSource) -> Self {
        Self { decision, source }
    }

    /// The decision.
    #[must_use]
    pub const fn decision(&self) -> GcraDecision {
        self.decision
    }

    /// The store that decided.
    #[must_use]
    pub const fn source(&self) -> GcraSource {
        self.source
    }

    /// Whether the attempt was admitted.
    #[must_use]
    pub const fn is_allowed(&self) -> bool {
        matches!(self.decision, GcraDecision::Allowed { .. })
    }
}

/// Why [`gcra_acquire`](crate::CacheBackend::gcra_acquire) gave no decision. Treat every case
/// as "not admitted" where the budget guards credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum GcraError {
    /// The key is longer than [`MAX_GCRA_KEY_BYTES`]. Nothing changed.
    #[error("GCRA key is {len} bytes long; at most {max} bytes are allowed")]
    InvalidKey {
        /// The key's length in bytes.
        len: usize,
        /// [`MAX_GCRA_KEY_BYTES`].
        max: usize,
    },
    /// The clock reads before the Unix epoch or after about the year 2112. Nothing changed.
    #[error("the clock is outside the range GCRA can represent")]
    ClockOutOfRange,
    /// The backend cannot decide atomically. Nothing changed.
    #[error("the cache backend cannot decide GCRA acquisitions atomically")]
    Unsupported,
    /// The stored state is not a bucket (another type or a value out of range). Nothing changed.
    #[error("the stored GCRA state is not a valid bucket")]
    CorruptState,
    /// The shared store was unavailable under [`GcraFallback::Refuse`]. A timed-out operation may
    /// still have recorded the attempt, so a retry can consume budget twice (only over-counting).
    #[error("the shared GCRA store is unavailable")]
    Unavailable,
    /// The shared store rejected the operation with a deterministic command error (a permission
    /// or scripting error). Never falls back, since falling back would quietly make every
    /// acquisition per-instance while the store looks healthy.
    #[error("the shared GCRA store rejected the operation")]
    CommandFailed,
}

#[cfg(feature = "memory")]
/// Checks a key against [`MAX_GCRA_KEY_BYTES`].
pub(crate) const fn check_key(key: &str) -> Result<(), GcraError> {
    if key.len() > MAX_GCRA_KEY_BYTES {
        return Err(GcraError::InvalidKey {
            len: key.len(),
            max: MAX_GCRA_KEY_BYTES,
        });
    }
    Ok(())
}

#[cfg(feature = "memory")]
/// `now` in whole microseconds since the Unix epoch (a [`TimeSource`] reading is already whole
/// microseconds), or `None` before the epoch or after [`MAX_GCRA_NOW_MICROS`].
pub(crate) fn now_micros(now: DateTime<Utc>) -> Option<u64> {
    u64::try_from(now.timestamp_micros())
        .ok()
        .filter(|micros| *micros <= MAX_GCRA_NOW_MICROS)
}

#[cfg(feature = "memory")]
/// One GCRA step: the decision, and the new TAT to store when admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GcraStep {
    pub(crate) decision: GcraDecision,
    pub(crate) new_tat: Option<u64>,
}

#[cfg(feature = "memory")]
/// Computes one step from the stored TAT (`None` when absent). `None` when the next TAT would
/// leave the exact range (a corrupt or far-future stored value). Mirrored line for line by the
/// Redis script.
pub(crate) fn step(stored_tat: Option<u64>, now: u64, limit: GcraLimit) -> Option<GcraStep> {
    let period = limit.period_micros();
    let tat = stored_tat.map_or(now, |stored| stored.max(now));
    // How far the bucket is ahead of `now`, and how far it may be: `(B − 1) × T`. Both are
    // computed before any new TAT, so a limited attempt never depends on the next TAT fitting.
    // `tat` is at least `now`, so this never saturates.
    let ahead = tat.saturating_sub(now);
    // Bounded by MAX_GCRA_SPAN when the limit was built, so this never saturates.
    let tolerance = period.saturating_mul(u64::from(limit.burst.get().saturating_sub(1)));
    if ahead > tolerance {
        // At most one period in a steady state. A wall clock that stepped back (or a stored TAT
        // from a clock that ran ahead) puts the bucket further ahead; the bucket still refuses,
        // but the hint stays at one period instead of growing by the step.
        return Some(GcraStep {
            decision: GcraDecision::Limited {
                retry_after: Duration::from_micros(ahead.saturating_sub(tolerance).min(period)),
            },
            new_tat: None,
        });
    }
    // Admitted: `new_tat ≤ now + B × T`, below 2^53 whenever `now` is in range; the check only
    // guards a corrupt stored value.
    let new_tat = tat
        .checked_add(period)
        .filter(|new_tat| *new_tat <= MAX_GCRA_TAT_MICROS)?;
    let remaining = u32::try_from(tolerance.saturating_sub(ahead).checked_div(period)?).ok()?;
    Some(GcraStep {
        decision: GcraDecision::Allowed { remaining },
        new_tat: Some(new_tat),
    })
}

#[cfg(feature = "memory")]
pub(crate) use store::GcraStore;

/// The bucket map of the memory backend and of the Redis fallback.
#[cfg(feature = "memory")]
mod store {
    use std::collections::{BTreeSet, HashMap};
    use std::num::NonZeroUsize;
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

    use super::{
        GcraDecision, GcraError, GcraLimit, GcraRefusal, GcraSource, TimeSource, check_key,
        now_micros, step,
    };
    use crate::metrics::{CacheMetrics, GcraEvent};
    use aster_forge_logging::FailureEdge;

    /// Buckets under one mutex. Every acquisition is one critical section without an `await`:
    /// it reads the clock (after taking the lock), decides and writes, so it is linearizable and
    /// cancelling the future cannot leave a half-applied update. Nothing else is locked while it
    /// is held, and the metrics recorder is called after it is released.
    pub(crate) struct GcraStore {
        inner: Mutex<Buckets>,
        capacity: NonZeroUsize,
        source: GcraSource,
        metrics: CacheMetrics,
        /// Whether the map is refusing new buckets: a client drives refusals with unique keys,
        /// so the first of a run warns and the repeats are DEBUG (P3).
        full: FailureEdge,
    }

    /// A bucket is live iff its TAT is later than `now`; at or after its TAT it equals an empty
    /// bucket, so dropping it changes nothing. `by_tat` orders buckets by expiry, so the earliest
    /// one is known without a scan; it holds exactly one entry per bucket.
    /// Whether [`Buckets::make_room`] made room for one more bucket.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Room {
        Made,
        /// Every bucket is still live.
        AllLive,
    }

    #[derive(Default)]
    struct Buckets {
        tats: HashMap<Arc<str>, u64>,
        by_tat: BTreeSet<(u64, Arc<str>)>,
    }

    impl Buckets {
        fn insert(&mut self, key: &str, tat: u64) {
            let key: Arc<str> = match self.tats.get_key_value(key) {
                Some((existing, old_tat)) => {
                    let existing = Arc::clone(existing);
                    self.by_tat.remove(&(*old_tat, Arc::clone(&existing)));
                    existing
                }
                None => Arc::from(key),
            };
            self.tats.insert(Arc::clone(&key), tat);
            self.by_tat.insert((tat, key));
        }

        /// Makes room for one more bucket by dropping expired ones from the front of the index.
        fn make_room(&mut self, now: u64, capacity: usize) -> Room {
            while self.tats.len() >= capacity {
                match self.by_tat.first() {
                    Some((tat, _)) if *tat <= now => {
                        if let Some((_, key)) = self.by_tat.pop_first() {
                            self.tats.remove(&key);
                        }
                    }
                    _ => return Room::AllLive,
                }
            }
            Room::Made
        }
    }

    impl GcraStore {
        pub(crate) fn new(
            capacity: NonZeroUsize,
            source: GcraSource,
            metrics: CacheMetrics,
        ) -> Self {
            Self {
                inner: Mutex::new(Buckets::default()),
                capacity,
                source,
                metrics,
                full: FailureEdge::new(),
            }
        }

        fn lock(&self) -> MutexGuard<'_, Buckets> {
            self.inner.lock().unwrap_or_else(PoisonError::into_inner)
        }

        /// One acquisition; see [`crate::CacheBackend::gcra_acquire`].
        pub(crate) fn acquire(
            &self,
            key: &str,
            limit: GcraLimit,
            clock: &dyn TimeSource,
        ) -> Result<GcraDecision, GcraError> {
            check_key(key)?;
            let mut buckets = self.lock();
            // Read after the lock wait: a time read before it could be stale and over-admit.
            #[expect(
                clippy::disallowed_methods,
                reason = "exemption 3 of #404: read after the bucket mutex, which is this backend's own lock; aster_forge_cache has no aster_forge_db"
            )]
            let reading = clock.now();
            let now = now_micros(reading).ok_or(GcraError::ClockOutOfRange)?;
            let stored = buckets.tats.get(key).copied().filter(|tat| *tat > now);
            let step = step(stored, now, limit).ok_or(GcraError::CorruptState)?;
            let Some(new_tat) = step.new_tat else {
                return Ok(step.decision);
            };
            let present = buckets.tats.contains_key(key);
            if !present && buckets.make_room(now, self.capacity.get()) == Room::AllLive {
                // The edge moves under the bucket lock, in the order the map changed; the log
                // and the metrics come after it is released.
                let starts_run = self.full.failed() == aster_forge_logging::FailureRun::Started;
                drop(buckets);
                if starts_run {
                    aster_forge_logging::warn!(
                        capacity = self.capacity.get(),
                        source = self.source.as_str(),
                        "GCRA bucket map is full of live buckets; refusing to start new buckets"
                    );
                } else {
                    aster_forge_logging::debug!(
                        capacity = self.capacity.get(),
                        source = self.source.as_str(),
                        "GCRA bucket map still full; refusing a new bucket"
                    );
                }
                self.metrics.record_gcra(GcraEvent::CapacityExhausted {
                    source: self.source,
                });
                return Ok(GcraDecision::Refused {
                    reason: GcraRefusal::CapacityExhausted,
                });
            }
            buckets.insert(key, new_tat);
            let ends_run =
                !present && self.full.recovered() == aster_forge_logging::Recovery::RunEnded;
            drop(buckets);
            if ends_run {
                aster_forge_logging::info!(
                    capacity = self.capacity.get(),
                    source = self.source.as_str(),
                    "GCRA bucket map has room again"
                );
            }
            Ok(step.decision)
        }
    }

    /// What the GCRA tests read back from a store: they need its private buckets and lock.
    #[cfg(test)]
    mod tests {
        use super::GcraStore;

        impl GcraStore {
            /// Whether the bucket lock is held right now (by the acquisition that reads the
            /// clock, in the test that checks the clock is read under it).
            pub(crate) fn lock_is_held(&self) -> bool {
                matches!(
                    self.inner.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                )
            }

            /// How many buckets the map and the TAT index hold; they always agree.
            pub(crate) fn bucket_counts(&self) -> (usize, usize) {
                let buckets = self.lock();
                (buckets.tats.len(), buckets.by_tat.len())
            }
        }
    }
}

#[cfg(all(test, feature = "memory"))]
pub(crate) mod tests;
