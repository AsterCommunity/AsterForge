//! Cache metrics hook.
//!
//! Backends report runtime degradation to a [`CacheMetricsRecorder`] themselves, at the point
//! where it happens, so counting never depends on a caller remembering to do it. The recorder
//! decides labels and instruments; this crate never depends on a metrics backend. Every backend
//! constructor takes a [`CacheMetrics`]: [`CacheMetrics::new`] with a recorder, or
//! [`CacheMetrics::disabled`] as an explicit, visible choice not to count.

use std::sync::Arc;

use crate::GcraSource;

/// One GCRA event worth counting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum GcraEvent {
    /// The shared store (Redis) was unavailable for an acquisition: circuit open, connection
    /// failure, timeout or a transient server state. Recorded before the fallback applies.
    RedisUnavailable,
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
    /// Records one GCRA event. Called outside every cache lock; keep it cheap.
    fn record_gcra(&self, event: GcraEvent);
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

    #[cfg_attr(
        not(feature = "memory"),
        expect(dead_code, reason = "only the backends behind `memory` record events")
    )]
    pub(crate) fn record_gcra(&self, event: GcraEvent) {
        if let Some(recorder) = &self.recorder {
            recorder.record_gcra(event);
        }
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
