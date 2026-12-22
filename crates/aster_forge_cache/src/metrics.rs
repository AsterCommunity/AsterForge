//! Cache metrics hook.
//!
//! Backends report every runtime degradation ([`CacheEvent`]) to a [`CacheMetricsRecorder`]
//! themselves, at the point where it happens, so counting never depends on a caller remembering
//! to do it. The recorder decides labels and instruments (`aster_forge_metrics` ships one behind
//! its `cache` feature); this crate never depends on a metrics backend. Every backend
//! constructor takes a [`CacheMetrics`]: [`CacheMetrics::new`] with a recorder, or
//! [`CacheMetrics::disabled`] as an explicit, visible choice not to count.

use std::sync::Arc;

use crate::GcraSource;

/// One cache event worth counting: a runtime degradation, or its end.
///
/// `#[non_exhaustive]` on purpose (#915): an event added later is counted by a product's wildcard
/// arm as a missed count, not a correctness break.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CacheEvent {
    /// A GCRA event.
    Gcra(GcraEvent),
    /// The Redis fallback circuit opened: Redis became unavailable and the local cache serves.
    /// Recorded once per outage, on the transition, not for every operation while open.
    RedisCircuitOpened {
        /// What opened it.
        reason: RedisCircuitReason,
    },
    /// The Redis fallback circuit closed: an operation succeeded after an outage. Recorded once
    /// per outage.
    RedisCircuitClosed,
    /// Redis answered an operation with a deterministic command error (WRONGTYPE, NOPERM, a
    /// script error). The circuit stays closed; recorded for every such answer.
    RedisCommandFailed {
        /// The cache operation, such as `get_bytes` or `gcra_acquire`.
        operation: &'static str,
    },
    /// Redis did not answer at startup and [`CacheBackendFailurePolicy::FallbackToMemory`]
    /// started the Redis cache with its fallback circuit open: it serves from the local fallback
    /// and reconnects by itself ([`Self::RedisCircuitClosed`] when it does).
    ///
    /// [`CacheBackendFailurePolicy::FallbackToMemory`]: crate::CacheBackendFailurePolicy::FallbackToMemory
    StartedOnLocalFallback,
    /// Group deletes Redis had not confirmed grew past their bound and were replaced by the
    /// invalidation of their root groups: nothing is lost, but more is invalidated than asked.
    GroupDeletesCollapsed,
    /// Byte-key deletes Redis had not confirmed grew past their bound, so the oldest were
    /// evicted (recorded once per evicted key): this instance's reads of those keys fall back
    /// to their Redis TTL window. Counted and visible instead of a silent resurface.
    ByteDeletesEvicted,
}

/// Why the Redis fallback circuit opened.
///
/// `#[non_exhaustive]` on purpose (#915): a reason added later is counted by a product's wildcard
/// arm as a missed count, not a correctness break.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RedisCircuitReason {
    /// The connection failed or the server is in a transient state (`LOADING`, `TRYAGAIN`, ...).
    Unavailable,
    /// An operation exceeded the operation timeout.
    Timeout,
}

/// One GCRA event worth counting.
///
/// `#[non_exhaustive]` on purpose (#915): an event added later is counted by a product's wildcard
/// arm as a missed count, not a correctness break.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum GcraEvent {
    /// The shared store (Redis) did not answer for an acquisition: circuit open, connection
    /// failure, timeout or a transient server state, or its deferred checks still wait for an
    /// answer. Recorded before the fallback applies.
    RedisUnavailable,
    /// Redis answers but failed the deferred checks of the acquisition's limiter, so the
    /// acquisition took its fallback. Recorded before the fallback applies.
    RedisUnfit,
    /// [`GcraLimiter::new`](crate::GcraLimiter::new) found Redis unavailable on a cache started
    /// under [`CacheBackendFailurePolicy::FallbackToMemory`](crate::CacheBackendFailurePolicy::FallbackToMemory):
    /// the checks wait until Redis answers, and acquisitions use their fallback until then.
    ChecksDeferred,
    /// Redis answered but failed the deferred checks (too old, may evict, refused `INFO`): GCRA
    /// stays on its fallback and the checks run again later. Recorded for every failed check.
    LateChecksFailed,
    /// This instance's local bucket decided instead ([`crate::GcraFallback::Local`]).
    FallbackUsed,
    /// A new bucket was refused because the bucket map was full of live buckets.
    CapacityExhausted {
        /// The store that was full.
        source: GcraSource,
    },
}

/// Receives cache metrics from the backends.
pub trait CacheMetricsRecorder: Send + Sync {
    /// Records one event. Called outside every cache lock; keep it cheap.
    fn record(&self, event: CacheEvent);
}

/// The metrics a backend reports to: a recorder, or explicitly none.
#[derive(Clone)]
pub struct CacheMetrics {
    recorder: Option<Arc<dyn CacheMetricsRecorder>>,
}

impl CacheMetrics {
    /// Reports to `recorder`.
    #[must_use]
    pub fn new(recorder: Arc<dyn CacheMetricsRecorder>) -> Self {
        Self {
            recorder: Some(recorder),
        }
    }

    /// Reports nothing: an explicit choice (tests, tools), visible at the call site.
    #[must_use]
    pub const fn disabled() -> Self {
        Self { recorder: None }
    }

    pub(crate) fn record(&self, event: CacheEvent) {
        if let Some(recorder) = &self.recorder {
            recorder.record(event);
        }
    }

    #[cfg_attr(
        not(feature = "memory"),
        expect(dead_code, reason = "only the backends behind `memory` record events")
    )]
    pub(crate) fn record_gcra(&self, event: GcraEvent) {
        self.record(CacheEvent::Gcra(event));
    }
}

impl std::fmt::Debug for CacheMetrics {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CacheMetrics")
            .field("enabled", &self.recorder.is_some())
            .finish()
    }
}

#[cfg(all(test, feature = "memory"))]
mod tests {
    use super::{CacheEvent, CacheMetrics, GcraEvent};

    /// A recorder receives each event exactly once; `disabled` has nowhere to send one.
    #[test]
    fn events_reach_the_recorder_once_and_disabled_records_nothing() {
        let recorder = std::sync::Arc::new(crate::rate::gcra::tests::CountingRecorder::default());
        let metrics = CacheMetrics::new(recorder.clone());
        metrics.record(CacheEvent::RedisCircuitClosed);
        metrics.record_gcra(GcraEvent::FallbackUsed);
        assert_eq!(
            *recorder.others.lock().unwrap(),
            [CacheEvent::RedisCircuitClosed]
        );
        assert_eq!(*recorder.events.lock().unwrap(), [GcraEvent::FallbackUsed]);

        let disabled = CacheMetrics::disabled();
        disabled.record(CacheEvent::StartedOnLocalFallback);
        assert_eq!(format!("{disabled:?}"), "CacheMetrics { enabled: false }");
        assert_eq!(recorder.others.lock().unwrap().len(), 1, "nothing leaked");
    }
}
