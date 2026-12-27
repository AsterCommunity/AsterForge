//! The tasks domain's own upkeep (#706): finished tasks and scheduled task events past the
//! product's retention.

use std::time::Duration;

use aster_forge_config::system::ConfigKey;
use futures::FutureExt as _;
use futures::future::BoxFuture;

use crate::{
    Retention, RetentionDays, ScheduledEvents, ScheduledRunOutcome, ScheduledTask,
    ScheduledTaskName, TaskFilter, TaskQueue, UpkeepSettings, UpkeepSteps,
};

/// The upkeep's name in the product's catalog.
const NAME: ScheduledTaskName = ScheduledTaskName::new("com.astercosm.forge.tasks.upkeep");

impl TaskQueue {
    /// The queue's upkeep, one scheduled task for the product's leased group. Every run, with
    /// the retention stored under `retention` (read on every run):
    ///
    /// - deletes the finished tasks of this queue's namespace, and the scheduled task events of
    ///   the group the task is registered in (`events`, from
    ///   [`ScheduledRuntimeTaskGroup::events`](crate::ScheduledRuntimeTaskGroup::events): the
    ///   scheduler's namespace, which may differ from the queue's), older than the retention,
    ///   unless it keeps them forever, each until it catches up or the run's time budget is spent
    ///   ([`UpkeepSteps::drain`]);
    /// - then, whatever the retention, rechecks the namespace's quarantined tasks, readmitting
    ///   each that decodes again, and reports their count (the store's reconcile).
    ///
    /// Kept forever (a retention of 0, or one that does not read), a run is the recheck alone.
    /// Task scratch directories stay the product's to clean.
    #[must_use]
    pub fn upkeep<R: Send + Sync + 'static>(
        &self,
        events: ScheduledEvents,
        settings: &UpkeepSettings<R>,
        retention: &'static ConfigKey<RetentionDays, R>,
    ) -> ScheduledTask<
        impl Fn() -> Duration + Send + Sync + 'static,
        impl Fn() -> BoxFuture<'static, ScheduledRunOutcome> + Send + Sync + 'static,
    > {
        let queue = self.clone();
        let retention = std::sync::Arc::new(settings.retention(retention));
        settings.task(NAME, "Task upkeep", move || {
            let (queue, events, retention) = (
                queue.clone(),
                events.clone(),
                std::sync::Arc::clone(&retention),
            );
            async move {
                let mut steps = UpkeepSteps::default();
                if let Retention::For(retention) = retention.read() {
                    let finished = TaskFilter::default();
                    steps
                        .drain("finished tasks", "tasks", |limit| {
                            queue.purge_finished_retention(
                                &finished,
                                retention,
                                u64::from(limit.get()),
                            )
                        })
                        .await;
                    steps
                        .drain("scheduled task events", "scheduled_events", |limit| {
                            events.purge(retention, limit)
                        })
                        .await;
                }
                steps.record(
                    "quarantined tasks",
                    "quarantine",
                    queue.store.reconcile(&queue.namespace).await.map(|()| 0),
                );
                steps.outcome()
            }
            .boxed()
        })
    }
}
