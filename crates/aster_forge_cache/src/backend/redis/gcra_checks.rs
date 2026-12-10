//! GCRA's startup checks when Redis was unreachable at startup (#614).
//!
//! A cache built under [`CacheBackendFailurePolicy::FallbackToMemory`] starts with an open
//! fallback circuit when Redis does not answer. [`GcraLimiter::new`] cannot read `INFO` then, and
//! refusing to start would undo the policy the product chose. So the checks are deferred:
//!
//! ```text
//!   checks run at GcraLimiter::new
//!     ├─ pass ──────────────────────────────────────────────▶ Redis decides GCRA
//!     ├─ fail, Redis answered (too old, evicts, NOPERM) ────▶ refuse to start (as always)
//!     └─ Redis unavailable
//!          ├─ ReturnError ──────────────────────────────────▶ refuse to start (as always)
//!          └─ FallbackToMemory ─▶ Pending
//!
//!   Pending / Failed: every acquisition takes the caller's GcraFallback, as during an outage.
//!   An acquisition or health check reruns the checks when the circuit lets a probe through
//!   (Failed: at most once per fallback cooldown):
//!     ├─ pass ──────────────────▶ Redis decides GCRA (INFO once)
//!     ├─ Redis unavailable ─────▶ the circuit opens again; still Pending
//!     └─ Redis answered, unfit ─▶ Failed: ERROR once per failing run, GcraEvent::LateChecksFailed,
//!                                health degraded with the reason; rechecked later
//! ```
//!
//! [`CacheBackendFailurePolicy::FallbackToMemory`]: crate::CacheBackendFailurePolicy::FallbackToMemory
//! [`GcraLimiter::new`]: crate::GcraLimiter::new

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::{GcraStartupError, RedisEvictionPolicy};

/// Whether GCRA acquisitions may use Redis yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GcraReadiness {
    /// No check is outstanding: Redis decides.
    Redis,
    /// The checks have not passed (or another call is running them): the caller's fallback
    /// decides.
    Fallback,
}

/// The checks still owed, and the last time Redis failed them.
#[derive(Debug)]
pub(super) struct Deferred {
    pub(super) eviction: RedisEvictionPolicy,
    /// Set once Redis answered and failed the checks: the reason, and when to check again.
    pub(super) failed: Option<(GcraStartupError, Instant)>,
}

/// The deferred-check state of one Redis cache.
#[derive(Debug, Default)]
pub(super) struct DeferredGcraChecks {
    /// The fast path: `true` while checks are owed. Set before the state, cleared after it.
    owed: AtomicBool,
    /// The owed checks; held while a call reruns them, so only one call checks at a time.
    pub(super) state: tokio::sync::Mutex<Option<Deferred>>,
    /// Whether the late checks are failing (ERROR once per failing run).
    pub(super) failing: aster_forge_logging::FailureEdge,
}

impl DeferredGcraChecks {
    /// Whether checks are owed: GCRA must not reach Redis until they pass.
    pub(super) fn owed(&self) -> bool {
        self.owed.load(Ordering::Acquire)
    }

    /// Records that the checks for `eviction` are owed.
    pub(super) async fn defer(&self, eviction: RedisEvictionPolicy) {
        let mut state = self.state.lock().await;
        *state = Some(Deferred {
            eviction,
            failed: None,
        });
        self.owed.store(true, Ordering::Release);
    }

    /// The owed checks, for the one call that may rerun them; `None` when another call is
    /// running them.
    pub(super) fn try_lock(&self) -> Option<tokio::sync::MutexGuard<'_, Option<Deferred>>> {
        self.state.try_lock().ok()
    }

    /// Clears the owed checks under their lock: Redis passed them.
    pub(super) fn settle(&self, state: &mut Option<Deferred>) {
        *state = None;
        self.owed.store(false, Ordering::Release);
    }

    /// Why Redis failed the late checks, while it does.
    pub(super) async fn failure(&self) -> Option<GcraStartupError> {
        self.state
            .lock()
            .await
            .as_ref()
            .and_then(|deferred| deferred.failed.as_ref())
            .map(|(error, _)| error.clone())
    }
}

/// Whether a check error means Redis did not answer (an outage), as opposed to an answer that
/// fails the checks.
pub(super) const fn is_unavailable(error: &GcraStartupError) -> bool {
    matches!(
        error,
        GcraStartupError::RedisUnavailable { .. } | GcraStartupError::RedisTimedOut { .. }
    )
}
