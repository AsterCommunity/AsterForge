//! Contract tests for consumer diagnostics: spawned claims keep runner identity, wakeup
//! triggering, and timing, and store errors classify into safe, bounded status fields.
#![cfg(feature = "runtime-component")]

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use aster_forge_logging::test_support::CapturedLogs;
use aster_forge_runtime::{AsterRuntime, RuntimeComponentKind, RuntimeServiceComponent};
use aster_forge_tasks::{
    BackgroundTaskComponent, TaskConsumer, TaskConsumerConfig, TaskDispatchOutcome, TaskWakeup,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// A store failure whose text must stay out of WARN: it stands for a driver error quoting a DSN.
#[derive(Debug, thiserror::Error)]
#[error("SECRET-database-DSN-canary")]
struct CanaryFailure;

#[derive(Clone)]
struct FailingConsumer {
    wakeup: TaskWakeup,
    claimed: Arc<Notify>,
}

impl TaskConsumer for FailingConsumer {
    type Task = ();
    type Error = CanaryFailure;
    fn name(&self) -> &'static str {
        "fallback"
    }
    fn concurrency(&self) -> usize {
        1
    }
    fn poll_interval(&self) -> Duration {
        Duration::from_mins(1)
    }
    fn wakeup(&self) -> &TaskWakeup {
        &self.wakeup
    }
    fn error_kind(&self, _: &Self::Error) -> &'static str {
        "database_unavailable"
    }
    fn claim(&self, _: usize) -> impl Future<Output = Result<Vec<()>, Self::Error>> + Send {
        self.claimed.notify_one();
        std::future::ready(Err(CanaryFailure))
    }
    // Never called: nothing is claimed.
    fn execute(
        &self,
        (): (),
        _: CancellationToken,
    ) -> impl Future<Output = Result<TaskDispatchOutcome, Self::Error>> + Send {
        std::future::pending()
    }
    fn release_unstarted(&self, (): ()) -> impl Future<Output = Result<(), Self::Error>> + Send {
        std::future::pending()
    }
}

#[tokio::test]
async fn spawned_claims_keep_identity_trigger_timing_and_safe_error_classification() {
    let logs = CapturedLogs::new();
    let consumer = FailingConsumer {
        wakeup: TaskWakeup::default(),
        claimed: Arc::new(Notify::new()),
    };
    let component = BackgroundTaskComponent::new("consumers")
        .consumer(consumer.clone(), TaskConsumerConfig::default());
    let status = component.consumer_statuses().remove(0);
    let claimed = Arc::clone(&consumer.claimed);
    // The service ends once the claim's failure is recorded; the runtime then stops the runner.
    let service = async move {
        claimed.notified().await;
        while status.ready() || !status.is_running() {
            tokio::task::yield_now().await;
        }
    };
    let result = logs
        .capture_future(
            AsterRuntime::builder()
                .component(RuntimeServiceComponent::new(
                    "service",
                    RuntimeComponentKind::Core,
                    service,
                    CancellationToken::new(),
                    || async {},
                ))
                .component(component)
                .run(),
        )
        .await;
    assert!(result.is_ok(), "{result:?}");
    let text = logs.text();
    for field in [
        "consumer=fallback",
        "consumer_id=",
        "wakeup_id=",
        "task consumer claim started",
        "claim_sequence=1",
        "trigger=startup",
        "elapsed_ms=",
        "error_kind=database_unavailable",
    ] {
        assert!(text.contains(field), "missing {field}: {text}");
    }
    // The product's error reaches only DEBUG, escaped; WARN carries its classification.
    let events = logs.events();
    let warn = events
        .iter()
        .find(|event| event.message == "task consumer claim failed; retrying with backoff")
        .expect("the claim failure is logged");
    assert_eq!(warn.level, aster_forge_logging::Level::Warn);
    assert!(warn.field("error").is_none(), "{warn:?}");
    let debug = events
        .iter()
        .find(|event| event.message == "task consumer claim failed")
        .expect("the product error is logged at DEBUG");
    assert_eq!(debug.level, aster_forge_logging::Level::Debug);
    assert_eq!(debug.field("error"), Some("\"SECRET-database-DSN-canary\""));
}
