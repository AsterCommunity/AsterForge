//! The external sign-in's upkeep (#706): its login and pending flows that expired.

use std::time::Duration;

use aster_forge_tasks::{
    ScheduledRunOutcome, ScheduledTask, ScheduledTaskName, UpkeepSettings, UpkeepSteps,
};
use futures::FutureExt as _;
use futures::future::BoxFuture;

use super::sign_in::ExternalStores;

/// The upkeep's name in the product's catalog.
const NAME: ScheduledTaskName = ScheduledTaskName::new("com.astercosm.forge.auth.external.upkeep");

impl ExternalStores {
    /// The external sign-in's upkeep, one scheduled task for the product's leased group: every
    /// run deletes the expired login and pending flows, until it catches up or the run's time
    /// budget is spent ([`UpkeepSteps::drain`]). Each flow carries its own expiry, so no
    /// retention setting applies.
    #[must_use]
    pub fn upkeep<R: Send + Sync + 'static>(
        &self,
        settings: &UpkeepSettings<R>,
    ) -> ScheduledTask<
        impl Fn() -> Duration + Send + Sync + 'static,
        impl Fn() -> BoxFuture<'static, ScheduledRunOutcome> + Send + Sync + 'static,
    > {
        let stores = self.clone();
        settings.task(NAME, "External sign-in upkeep", move || {
            let stores = stores.clone();
            async move {
                let mut steps = UpkeepSteps::default();
                steps
                    .drain(
                        "expired external sign-in flows",
                        "external_flows",
                        |limit| stores.delete_expired_flows(limit),
                    )
                    .await;
                steps.outcome()
            }
            .boxed()
        })
    }
}
