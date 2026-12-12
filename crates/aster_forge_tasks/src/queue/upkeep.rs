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
    /// The queue's upkeep, one scheduled task for the product's leased group: every run deletes
    /// up to [`UPKEEP_BATCH`] finished tasks of this queue's namespace and as many events of its
    /// scheduled tasks (`schedules`, the product's [`ScheduledTaskDbStore`]) older than the
    /// retention stored under `retention`, read on every run.
    ///
    /// The finished-task purge runs whatever the retention, since it is also what rechecks and
    /// readmits repaired quarantined tasks ([`Self::purge_finished`]): kept forever, it deletes
    /// nothing. Task scratch directories stay the product's to clean.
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
                let keep = retention.read();
                let mut steps = UpkeepSteps::new();
                let finished_before = match keep {
                    Retention::For(retention) => retention,
                    Retention::Forever => Duration::MAX,
                };
                steps.record(
                    "finished tasks",
                    "tasks",
                    queue
                        .purge_finished(
                            &TaskFilter::default(),
                            finished_before,
                            u64::from(UPKEEP_BATCH.get()),
                        )
                        .await,
                );
                if let Retention::For(retention) = keep {
                    steps.record(
                        "scheduled task events",
                        "scheduled_events",
                        schedules
                            .purge_events(&queue.namespace, retention, UPKEEP_BATCH)
                            .await,
                    );
                }
                steps.outcome()
            }
            .boxed()
        })
    }
}
