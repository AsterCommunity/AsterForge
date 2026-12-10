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
//!   Pending / Failed: every acquisition takes the caller's GcraFallback, as during an outage
//!   (counted GcraEvent::RedisUnavailable while Pending, GcraEvent::RedisUnfit while Failed).
//!   An acquisition or health check reruns the checks when the circuit lets a probe through
//!   (Failed: at most once per fallback cooldown):
//!     ├─ pass ──────────────────▶ Redis decides GCRA (INFO once)
//!     ├─ Redis unavailable ─────▶ the circuit opens again; still Pending
//!     └─ Redis answered, unfit ─▶ Failed: ERROR once per failing run, GcraEvent::LateChecksFailed,
//!                                health degraded with the reason; rechecked later
//! ```
//!
//! The eviction policy is each limiter's own: the state above is kept per
//! [`RedisEvictionPolicy`], and an acquisition follows the state of its limiter's policy (carried
//! by its [`GcraReady`](crate::GcraReady)). On one evicting Redis, a `RequireNoEviction` limiter
//! stays on its fallback while an `AcceptEvictionRisk` limiter uses Redis.
//!
//! [`CacheBackendFailurePolicy::FallbackToMemory`]: crate::CacheBackendFailurePolicy::FallbackToMemory
//! [`GcraLimiter::new`]: crate::GcraLimiter::new

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::{GcraStartupError, RedisEvictionPolicy};

/// Whether GCRA acquisitions of one eviction policy may use Redis yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GcraReadiness {
    /// No check is outstanding: Redis decides.
    Redis,
    /// The checks have not passed: the caller's fallback decides, for this reason.
    Fallback(FallbackReason),
}

/// Why an acquisition Redis did not decide took the caller's fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FallbackReason {
    /// Redis did not answer (an outage, or the deferred checks still wait for an answer).
    Unavailable,
    /// Redis answered but failed the deferred checks.
    Unfit,
}

/// The owed checks of one policy, and the last time Redis failed them.
#[derive(Debug)]
pub(super) struct Deferred {
    /// Set once Redis answered and failed the checks: the reason, and when to check again.
    pub(super) failed: Option<(GcraStartupError, Instant)>,
}

/// The deferred-check state of one eviction policy.
#[derive(Debug, Default)]
pub(super) struct PolicyChecks {
    /// The fast path: `true` while checks are owed. Set before the state, cleared after it.
    owed: AtomicBool,
    /// Whether Redis answered and failed the last run, readable while a call holds the state.
    unfit: AtomicBool,
    /// The owed checks; held while a call reruns them, so only one call checks at a time.
    pub(super) state: tokio::sync::Mutex<Option<Deferred>>,
    /// Whether the late checks are failing (ERROR once per failing run).
    pub(super) failing: aster_forge_logging::FailureEdge,
}

impl PolicyChecks {
    /// Whether checks are owed: GCRA of this policy must not reach Redis until they pass.
    pub(super) fn owed(&self) -> bool {
        self.owed.load(Ordering::Acquire)
    }

    /// Why an acquisition takes the fallback while checks are owed.
    pub(super) fn fallback_reason(&self) -> FallbackReason {
        if self.unfit.load(Ordering::Acquire) {
            FallbackReason::Unfit
        } else {
            FallbackReason::Unavailable
        }
    }

    /// Records that the checks are owed. A policy already owed keeps its state.
    pub(super) async fn defer(&self) {
        let mut state = self.state.lock().await;
        if state.is_none() {
            *state = Some(Deferred { failed: None });
        }
        self.owed.store(true, Ordering::Release);
    }

    /// The owed checks, for the one call that may rerun them; `None` when another call is
    /// running them.
    pub(super) fn try_lock(&self) -> Option<tokio::sync::MutexGuard<'_, Option<Deferred>>> {
        self.state.try_lock().ok()
    }

    /// Records under their lock that Redis answered and failed the checks.
    pub(super) fn fail(&self, deferred: &mut Deferred, error: GcraStartupError, retry_at: Instant) {
        deferred.failed = Some((error, retry_at));
        self.unfit.store(true, Ordering::Release);
    }

    /// Clears the owed checks under their lock: Redis passed them.
    pub(super) fn settle(&self, state: &mut Option<Deferred>) {
        *state = None;
        self.unfit.store(false, Ordering::Release);
        self.owed.store(false, Ordering::Release);
    }

    /// Why Redis failed the late checks, while it does.
    async fn failure(&self) -> Option<GcraStartupError> {
        self.state
            .lock()
            .await
            .as_ref()
            .and_then(|deferred| deferred.failed.as_ref())
            .map(|(error, _)| error.clone())
    }
}

/// The deferred-check state of one Redis cache, per eviction policy.
#[derive(Debug, Default)]
pub(super) struct DeferredGcraChecks {
    require_no_eviction: PolicyChecks,
    accept_eviction_risk: PolicyChecks,
}

impl DeferredGcraChecks {
    /// Every eviction policy, in the order the health check reports them.
    pub(super) const POLICIES: [RedisEvictionPolicy; 2] = [
        RedisEvictionPolicy::RequireNoEviction,
        RedisEvictionPolicy::AcceptEvictionRisk,
    ];

    /// The state of `eviction`'s limiters.
    pub(super) const fn of(&self, eviction: RedisEvictionPolicy) -> &PolicyChecks {
        match eviction {
            RedisEvictionPolicy::RequireNoEviction => &self.require_no_eviction,
            RedisEvictionPolicy::AcceptEvictionRisk => &self.accept_eviction_risk,
        }
    }

    /// Why Redis failed the late checks of `eviction`, while it does.
    pub(super) async fn failure(&self, eviction: RedisEvictionPolicy) -> Option<GcraStartupError> {
        self.of(eviction).failure().await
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
