//! Run with `RUST_LOG=info,aster_forge_tasks=trace` and `--features runtime-component`.
//! The in-memory queue stands in for product persistence; it is not a durable store.

#![expect(
    clippy::map_err_ignore,
    reason = "a poisoned lock's error carries the guard, not a cause to keep"
)]

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aster_forge_runtime::{AsterRuntime, RuntimeComponentKind, RuntimeServiceComponent};
use aster_forge_tasks::{
    BackgroundTaskComponent, TaskConsumer, TaskConsumerConfig, TaskDispatchOutcome,
    TaskRuntimeStatus, TaskWakeup,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct Queue {
    name: &'static str,
    pending: Arc<Mutex<Vec<u64>>>,
    wakeup: TaskWakeup,
    stop: CancellationToken,
}

impl TaskConsumer for Queue {
    type Task = u64;
    type Error = std::io::Error;
    fn name(&self) -> &'static str {
        self.name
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
    // An in-memory queue answers at once: plain functions returning a ready future. A store
    // with I/O writes `async fn`.
    fn claim(
        &self,
        available: usize,
    ) -> impl Future<Output = Result<Vec<u64>, Self::Error>> + Send {
        std::future::ready(
            self.pending
                .lock()
                .map_err(|_| std::io::Error::other("queue unavailable"))
                .map(|mut pending| {
                    if available > 0 {
                        pending.pop().into_iter().collect()
                    } else {
                        Vec::new()
                    }
                }),
        )
    }
    fn execute(
        &self,
        task: u64,
        _: CancellationToken,
    ) -> impl Future<Output = Result<TaskDispatchOutcome, Self::Error>> + Send {
        aster_forge_logging::info!(task_id = task, lane = self.name, "example task completed");
        self.stop.cancel();
        std::future::ready(Ok(TaskDispatchOutcome::succeeded()))
    }
    fn release_unstarted(&self, task: u64) -> impl Future<Output = Result<(), Self::Error>> + Send {
        std::future::ready(
            self.pending
                .lock()
                .map_err(|_| std::io::Error::other("queue unavailable"))
                .map(|mut pending| pending.push(task)),
        )
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Console text at INFO; `RUST_LOG` (`target=level`) replaces the level, as in a product.
    let _logging =
        aster_forge_logging::Logging::from_config(&aster_forge_logging::LoggingConfig::default())
            .init(aster_forge_logging::StartupNotes::without_config_file())?;
    let wakeup = TaskWakeup::default();
    let stop = CancellationToken::new();
    let first = Queue {
        name: "archive",
        pending: Arc::default(),
        wakeup: wakeup.clone(),
        stop: stop.clone(),
    };
    let second = Queue {
        name: "fallback",
        pending: Arc::default(),
        wakeup: wakeup.clone(),
        stop: stop.clone(),
    };
    let component = BackgroundTaskComponent::new("consumers")
        .consumer(first, TaskConsumerConfig::default())
        .consumer(second.clone(), TaskConsumerConfig::default());
    let statuses = component.consumer_statuses();
    // The service enqueues one task once both lanes are ready, and ends when the fallback lane
    // has run it; the runtime then stops the consumers.
    let service = async move {
        while !statuses.iter().all(TaskRuntimeStatus::ready) {
            tokio::task::yield_now().await;
        }
        second
            .pending
            .lock()
            .map_err(|_| std::io::Error::other("queue unavailable"))?
            .push(1);
        wakeup.notify();
        stop.cancelled().await;
        Ok::<_, std::io::Error>(())
    };
    AsterRuntime::builder()
        .component(RuntimeServiceComponent::new(
            "example",
            RuntimeComponentKind::Core,
            service,
            CancellationToken::new(),
            || async {},
        ))
        .component(component)
        .run()
        .await??;
    Ok(())
}
