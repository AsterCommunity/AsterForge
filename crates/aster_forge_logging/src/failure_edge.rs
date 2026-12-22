//! Edge-triggered failure logging for repeating work (#294 P3).

use std::sync::atomic::{AtomicBool, Ordering};

/// Whether a repeating operation (a request path, a poll, a tick, an export) is in a failure run.
///
/// Policy P3 logs a cause that can repeat edge-triggered: the first failure of a run at WARN,
/// its repeats at DEBUG, and the first success after it at INFO, so an outage costs one WARN and
/// one INFO however long it lasts. `FailureEdge` tracks the run; the caller picks the level from
/// what it returns:
///
/// ```
/// use aster_forge_logging::{FailureEdge, FailureRun, Recovery, debug, info, warn};
///
/// fn report(edge: &FailureEdge, result: Result<(), std::io::Error>) {
///     match result {
///         Ok(()) => match edge.recovered() {
///             Recovery::RunEnded => info!("snapshot export recovered"),
///             Recovery::Unchanged => {}
///         },
///         Err(error) => {
///             let error = &error as &dyn std::error::Error;
///             match edge.failed() {
///                 FailureRun::Started => {
///                     warn!(error, "snapshot export failed; retrying next tick");
///                 }
///                 FailureRun::Continued => {
///                     debug!(error, "snapshot export failed; retrying next tick");
///                 }
///             }
///         }
///     }
/// }
///
/// let edge = FailureEdge::new();
/// report(&edge, Err(std::io::Error::other("refused"))); // WARN: the run starts
/// report(&edge, Err(std::io::Error::other("refused"))); // DEBUG: a repeat
/// report(&edge, Ok(())); // INFO: the run ends
/// report(&edge, Ok(())); // nothing
/// ```
///
/// The failure and the recovery are reported with two calls returning [`FailureRun`] and
/// [`Recovery`], and the caller writes the macros: an event's level is fixed at its call site, so
/// no method can choose it for the macros, and a caller may do more than log at the edge (switch
/// to a fallback, set a gauge).
///
/// # Sharing
///
/// One edge tracks one cause. Every place that runs the same operation must report to the same
/// edge, or each of them warns on its own: hold it in the shared state of the operation, behind
/// the `Arc` its clones already share (or wrap it in one), or in a `static` for process-wide
/// state ([`FailureEdge::new`] is `const`). Independent operations, such as exports to two
/// endpoints, get an edge each: with one shared edge, a success of one would end the other's run
/// and its next failure would warn again.
///
/// Concurrent callers are safe: exactly one [`failed`](Self::failed) returns
/// [`FailureRun::Started`] per run, and exactly one [`recovered`](Self::recovered) returns
/// [`Recovery::RunEnded`]. The edge orders nothing else: it is a log throttle, not a
/// synchronization point.
///
/// # No hysteresis
///
/// A success ends the run and the next failure starts a new one, so an operation alternating
/// between success and failure emits one WARN and one INFO per pair. A periodic operation keeps
/// its period bounded before using an edge (the OTLP exporter rejects an interval below one
/// second); the edge itself has no cooldown.
#[derive(Debug, Default)]
pub struct FailureEdge {
    failing: AtomicBool,
}

impl FailureEdge {
    /// An edge outside a failure run.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            failing: AtomicBool::new(false),
        }
    }

    /// Records a failure: [`FailureRun::Started`] when it starts a failure run (log at WARN),
    /// [`FailureRun::Continued`] for a repeat (log at DEBUG).
    #[must_use = "a failure that starts a run is logged at WARN, a repeat at DEBUG"]
    pub fn failed(&self) -> FailureRun {
        if self.failing.swap(true, Ordering::Relaxed) {
            FailureRun::Continued
        } else {
            FailureRun::Started
        }
    }

    /// Records a success: [`Recovery::RunEnded`] when it ends a failure run (log the recovery at
    /// INFO), [`Recovery::Unchanged`] otherwise (log nothing).
    #[must_use = "a success that ends a run is logged at INFO"]
    pub fn recovered(&self) -> Recovery {
        if self.failing.swap(false, Ordering::Relaxed) {
            Recovery::RunEnded
        } else {
            Recovery::Unchanged
        }
    }
}

/// What a failure did to its failure run ([`FailureEdge::failed`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureRun {
    /// The failure starts a run: log it at WARN (or switch to a fallback, set a gauge).
    Started,
    /// The run was already going: a repeat, logged at DEBUG.
    Continued,
}

/// What a success did to the failure run ([`FailureEdge::recovered`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    /// The success ends a run: log the recovery at INFO.
    RunEnded,
    /// No run was going, so nothing changed: log nothing.
    Unchanged,
}

#[cfg(test)]
mod tests;
