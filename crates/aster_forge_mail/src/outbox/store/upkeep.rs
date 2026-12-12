//! The mail outbox's upkeep (feature `runtime-component`, #706): finished rows past the
//! product's retention.

use std::time::Duration;

use aster_forge_config::system::ConfigKey;
use aster_forge_tasks::{
    Retention, RetentionDays, ScheduledRunOutcome, ScheduledTask, ScheduledTaskName, UPKEEP_BATCH,
    UpkeepSettings, UpkeepSteps,
};
use futures::FutureExt as _;
use futures::future::BoxFuture;

use super::MailOutboxStore;
use super::retention::MailOutboxRetention as _;

/// The upkeep's name in the product's catalog.
const NAME: ScheduledTaskName = ScheduledTaskName::new("com.astercosm.forge.mail.upkeep");

impl MailOutboxStore {
    /// The mail outbox's upkeep, one scheduled task for the product's leased group: every run
    /// deletes up to [`UPKEEP_BATCH`] finished rows (sent, failed, superseded) that finished
    /// longer ago than the retention stored under `retention` (read on every run; 0 keeps every
    /// row). A pending, retry or processing row is never deleted. A finished row holds no payload,
    /// only the recipient, template code and delivery metadata, so the retention bounds how long
    /// that stays. The dispatcher is not upkeep and stays its own component (#605).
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
        settings.task(NAME, "Mail outbox upkeep", move || {
            let (store, retention) = (store.clone(), std::sync::Arc::clone(&retention));
            async move {
                let mut steps = UpkeepSteps::default();
                if let Retention::For(retention) = retention.read() {
                    steps.record(
                        "finished mail outbox rows",
                        "mail_outbox_retention",
                        store.delete_expired(retention, UPKEEP_BATCH).await,
                    );
                }
                steps.outcome()
            }
            .boxed()
        })
    }
}
