//! The audit domain's upkeep (feature `tasks`, #706): rows past the product's retention.

use std::time::Duration;

use aster_forge_config::system::ConfigKey;
use aster_forge_tasks::{
    Retention, RetentionDays, ScheduledRunOutcome, ScheduledTask, ScheduledTaskName,
    UpkeepSettings, UpkeepSteps,
};
use futures::FutureExt as _;
use futures::future::BoxFuture;

use crate::AuditLogStore;
use crate::store::retention::AuditLogRetention as _;

/// The upkeep's name in the product's catalog.
const NAME: ScheduledTaskName = ScheduledTaskName::new("com.astercosm.forge.audit.upkeep");

impl AuditLogStore {
    /// The audit log's upkeep, one scheduled task for the product's leased group: every run
    /// deletes the rows older than the retention stored under `retention` (read on every run; 0
    /// keeps every row), oldest first, until it catches up or the run's time budget is spent
    /// ([`UpkeepSteps::drain`]); the next run goes on from what is left.
    #[must_use]
    pub fn upkeep<R: Send + Sync + 'static>(
        &self,
        settings: &UpkeepSettings<R>,
        retention: &'static ConfigKey<RetentionDays, R>,
    ) -> ScheduledTask<
        impl Fn() -> Duration + Send + Sync + 'static,
        impl Fn() -> BoxFuture<'static, ScheduledRunOutcome> + Send + Sync + 'static,
    > {
        let store = self.clone();
        let retention = std::sync::Arc::new(settings.retention(retention));
        settings.task(NAME, "Audit log upkeep", move || {
            let (store, retention) = (store.clone(), std::sync::Arc::clone(&retention));
            async move {
                let mut steps = UpkeepSteps::default();
                if let Retention::For(retention) = retention.read() {
                    steps
                        .drain("audit log rows", "audit_retention", |limit| {
                            store.delete_expired(retention, limit)
                        })
                        .await;
                }
                steps.outcome()
            }
            .boxed()
        })
    }
}
