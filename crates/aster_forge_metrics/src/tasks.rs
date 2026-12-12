//! The task queue's measurements (feature `tasks`): `aster_forge_tasks`' consumers report through
//! [`TaskQueueMetrics`] into the product's [`MetricsRecorder`](crate::MetricsRecorder), on the
//! `aster.task.*` instruments.

use aster_forge_tasks::{TaskMetric, TaskMetricsRecorder};

use crate::SharedMetricsRecorder;

/// `aster_forge_tasks::TaskMetricsRecorder` over the product's recorder: pass it to
/// `TaskConsumers::metrics(Arc::new(TaskQueueMetrics::new(recorder)))`.
///
/// | Measurement | Instrument | Labels |
/// | --- | --- | --- |
/// | `HandlerStarted`, `HandlerFinished` | `aster.task.handler.active` (+1, then -1) | `kind` |
/// | `HandlerFinished` | `aster.task.handler.duration` | `kind`, `result` |
/// | `Transition` | `aster.task.transitions` (and `aster.task.retries` for `retry`) | `kind`, `status` |
/// | `LeaseTakeover` | `aster.task.lease.takeovers` | `kind` |
/// | `Backlog` | `aster.task.pending`, `aster.task.pending.oldest_age` | none |
#[derive(Clone)]
pub struct TaskQueueMetrics {
    recorder: SharedMetricsRecorder,
}

impl TaskQueueMetrics {
    /// Reports into `recorder`.
    #[must_use]
    pub const fn new(recorder: SharedMetricsRecorder) -> Self {
        Self { recorder }
    }
}

impl std::fmt::Debug for TaskQueueMetrics {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TaskQueueMetrics")
            .finish_non_exhaustive()
    }
}

impl TaskMetricsRecorder for TaskQueueMetrics {
    fn record(&self, metric: TaskMetric) {
        let recorder = &self.recorder;
        match metric {
            TaskMetric::HandlerStarted { kind } => recorder.task_handler_active(kind.as_str(), 1),
            TaskMetric::HandlerFinished {
                kind,
                result,
                duration,
            } => {
                recorder.task_handler_active(kind.as_str(), -1);
                recorder.task_handler_finished(kind.as_str(), result, duration.as_secs_f64());
            }
            TaskMetric::LeaseTakeover { kind } => {
                recorder.record_task_lease_takeover(kind.as_str());
            }
            TaskMetric::Transition { kind, status } => {
                recorder.record_background_task_transition(kind.as_str(), status);
            }
            TaskMetric::Backlog {
                pending,
                oldest_age,
            } => {
                recorder.set_background_tasks_pending(pending);
                recorder.set_background_tasks_oldest_age_seconds(oldest_age.as_secs_f64());
            }
        }
    }
}
