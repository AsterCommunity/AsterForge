//! What the queue's consumers report to the product's metrics (#695): `aster_forge_metrics`
//! implements [`TaskMetricsRecorder`] (feature `tasks`).

use std::time::Duration;

use super::kind::TaskKindName;

/// Receives the queue's measurements. Called outside every lock and transaction; keep it cheap.
pub trait TaskMetricsRecorder: Send + Sync {
    /// Records one measurement.
    fn record(&self, metric: TaskMetric);
}

/// One measurement of the queue's consumers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskMetric {
    /// A handler started running a task of `kind`.
    HandlerStarted {
        /// The task's kind.
        kind: TaskKindName,
    },
    /// The handler of a task of `kind` returned after `duration`: `result` is `ok`, `error`,
    /// `stopped` (it was told to stop) or `panic`.
    HandlerFinished {
        /// The task's kind.
        kind: TaskKindName,
        /// How the handler returned.
        result: &'static str,
        /// How long it ran.
        duration: Duration,
    },
    /// A worker's write ended its attempt: `status` is `succeeded`, `failed`, `canceled`, `retry`
    /// (failed, due again later), `released` (given back at shutdown), `finish_failed` (its
    /// `on_finished_in` failed; due again later) or `set_aside` (finishing failed on every
    /// attempt).
    Transition {
        /// The task's kind.
        kind: TaskKindName,
        /// What the attempt ended as.
        status: &'static str,
    },
    /// A claim took over a task of `kind` whose worker's lease ended.
    LeaseTakeover {
        /// The task's kind.
        kind: TaskKindName,
    },
    /// The namespace's queued tasks, read after a claim (at most once per poll interval): how many are pending or due for a retry,
    /// and how long the oldest of them has been queued.
    Backlog {
        /// Queued tasks.
        pending: u64,
        /// The oldest one's age (zero with none).
        oldest_age: Duration,
    },
}
