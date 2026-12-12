//! The tasks domain's own upkeep (#706): finished tasks and scheduled task events past the
//! product's retention.

use std::time::Duration;

use aster_forge_config::system::ConfigKey;
use futures::FutureExt as _;
use futures::future::BoxFuture;

use crate::{
    Retention, RetentionDays, ScheduledRunOutcome, ScheduledTask, ScheduledTaskDbStore,
    ScheduledTaskName, TaskFilter, TaskQueue, UPKEEP_BATCH, UpkeepSettings, UpkeepSteps,
};

/// The upkeep's name in the product's catalog.
const NAME: ScheduledTaskName = ScheduledTaskName::new("com.astercosm.forge.tasks.upkeep");

impl TaskQueue {
    /// The queue's upkeep, one scheduled task for the product's leased group. Every run, with
    /// the retention stored under `retention` (read on every run):
    ///
    /// - deletes up to [`UPKEEP_BATCH`] finished tasks of this queue's namespace and as many
    ///   events of its scheduled tasks (`schedules`, the product's [`ScheduledTaskDbStore`])
    ///   older than the retention, unless it keeps them forever;
    /// - then, whatever the retention, rechecks the namespace's quarantined tasks, readmitting
    ///   each that decodes again, and reports their count (the store's reconcile, one query).
    ///
    /// Kept forever (a retention of 0, or one that does not read), a run is the recheck alone.
    /// Task scratch directories stay the product's to clean.
    #[must_use]
    pub fn upkeep<R: Send + Sync + 'static>(
        &self,
        schedules: ScheduledTaskDbStore,
        settings: &UpkeepSettings<R>,
        retention: &'static ConfigKey<RetentionDays, R>,
    ) -> ScheduledTask<
        impl Fn() -> Duration + Send + Sync + 'static,
        impl Fn() -> BoxFuture<'static, ScheduledRunOutcome> + Send + Sync + 'static,
    > {
        let queue = self.clone();
        let retention = std::sync::Arc::new(settings.retention(retention));
        settings.task(NAME, "Task upkeep", move || {
            let (queue, schedules, retention) = (
                queue.clone(),
                schedules.clone(),
                std::sync::Arc::clone(&retention),
            );
            async move {
                let mut steps = UpkeepSteps::new();
                if let Retention::For(retention) = retention.read() {
                    steps.record(
                        "finished tasks",
                        "tasks",
                        queue
                            .purge_finished(
                                &TaskFilter::default(),
                                retention,
                                u64::from(UPKEEP_BATCH.get()),
                            )
                            .await,
                    );
                    steps.record(
                        "scheduled task events",
                        "scheduled_events",
                        schedules
                            .purge_events(&queue.namespace, retention, UPKEEP_BATCH)
                            .await,
                    );
                }
                if let Err(error) = queue.store.reconcile(&queue.namespace).await {
                    steps.failed("rechecking the quarantined tasks", "quarantine", &error);
                }
                steps.outcome()
            }
            .boxed()
        })
    }
}
