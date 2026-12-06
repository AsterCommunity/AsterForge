//! Edge-triggered failure reporting for the repeating background work of this crate (#294 P3).

use std::sync::atomic::{AtomicBool, Ordering};

/// Whether a repeating operation (an export, a sampler tick) is in a failure run.
///
/// The caller logs the first failure of a run at WARN and its repeats at DEBUG, and the first
/// success after a run at INFO, so an outage costs one WARN and one INFO however long it lasts.
#[derive(Debug, Default)]
pub(crate) struct FailureEdge {
    failing: AtomicBool,
}

impl FailureEdge {
    /// Records a failure: `true` when it starts a failure run (log at WARN), `false` for a repeat
    /// (log at DEBUG).
    #[must_use]
    pub(crate) fn failed(&self) -> bool {
        !self.failing.swap(true, Ordering::Relaxed)
    }

    /// Records a success: `true` when it ends a failure run (log the recovery at INFO).
    #[must_use]
    pub(crate) fn recovered(&self) -> bool {
        self.failing.swap(false, Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests;
