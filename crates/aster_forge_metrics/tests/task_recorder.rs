//! `TaskQueueMetrics` maps each task queue measurement onto the product's recorder.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use aster_forge_metrics::{MetricsRecorder, TaskQueueMetrics};
use aster_forge_tasks::{TaskKindName, TaskMetric, TaskMetricsRecorder as _};

/// Every call the adapter makes, in order.
#[derive(Default)]
struct Calls(Mutex<Vec<String>>);

impl Calls {
    fn push(&self, call: String) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
    }
}

impl MetricsRecorder for Calls {
    fn enabled(&self) -> bool {
        true
    }

    fn task_handler_active(&self, kind: &'static str, delta: i64) {
        self.push(format!("active {kind} {delta}"));
    }

    fn task_handler_finished(&self, kind: &'static str, result: &'static str, seconds: f64) {
        self.push(format!("finished {kind} {result} {seconds}"));
    }

    fn record_background_task_transition(&self, kind: &'static str, status: &'static str) {
        self.push(format!("transition {kind} {status}"));
    }

    fn record_task_lease_takeover(&self, kind: &'static str) {
        self.push(format!("takeover {kind}"));
    }

    fn set_background_tasks_pending(&self, pending: u64) {
        self.push(format!("pending {pending}"));
    }

    fn set_background_tasks_oldest_age_seconds(&self, seconds: f64) {
        self.push(format!("oldest {seconds}"));
    }
}

#[test]
fn each_measurement_reaches_its_instrument() {
    const KIND: TaskKindName = TaskKindName::new("render");
    let calls = Arc::new(Calls::default());
    let metrics = TaskQueueMetrics::new(calls.clone());
    metrics.record(TaskMetric::HandlerStarted { kind: KIND });
    metrics.record(TaskMetric::HandlerFinished {
        kind: KIND,
        result: "ok",
        duration: Duration::from_millis(1_500),
    });
    metrics.record(TaskMetric::Transition {
        kind: KIND,
        status: "retry",
    });
    metrics.record(TaskMetric::LeaseTakeover { kind: KIND });
    metrics.record(TaskMetric::Backlog {
        pending: 3,
        oldest_age: Duration::from_secs(9),
    });
    assert_eq!(
        *calls.0.lock().unwrap_or_else(PoisonError::into_inner),
        [
            "active render 1",
            "active render -1",
            "finished render ok 1.5",
            "transition render retry",
            "takeover render",
            "pending 3",
            "oldest 9",
        ]
    );
}
