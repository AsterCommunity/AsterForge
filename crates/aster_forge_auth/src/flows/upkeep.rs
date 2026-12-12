//! The account flows' upkeep (#706): one scheduled task deleting what the auth domain lets
//! expire, so no product schedules these cleanups itself.

use std::time::Duration;

use aster_forge_tasks::{
    ScheduledRunOutcome, ScheduledTask, ScheduledTaskName, UPKEEP_BATCH, UpkeepSettings,
    UpkeepSteps,
};
use futures::FutureExt as _;
use futures::future::BoxFuture;

use super::AccountFlows;
use super::hooks::AccountHooks;
use crate::sessions::Sessions;
use crate::verification::expiry::ExpiredRows as _;

/// The upkeep's name in the product's catalog.
const NAME: ScheduledTaskName = ScheduledTaskName::new("com.astercosm.forge.auth.upkeep");

impl<H: AccountHooks> AccountFlows<H> {
    /// The account flows' upkeep, one scheduled task for the product's leased group. Every run
    /// deletes, up to [`UPKEEP_BATCH`] each:
    ///
    /// - `sessions`' ended sessions and expired pending sign-ins;
    /// - the verification links and codes that expired;
    /// - the allowance slots that are free again;
    /// - the registrations that were never activated within their window (the product's
    ///   [`AccountHooks::remove_unactivated_in`] decides each), and the names they held;
    ///
    /// and then gives every deleted account whose purge has not finished a live purge task, a
    /// bounded batch per run ([`AccountPurge`](super::AccountPurge)): a purge that failed for good
    /// is retried, and one an operator canceled is queued again, so a deleted account's content
    /// always goes.
    ///
    /// Every step runs whatever the earlier ones did; the run fails with the first failing
    /// step's code. Each table's rows carry their own expiry, so no retention setting applies.
    #[must_use]
    pub fn upkeep<R: Send + Sync + 'static>(
        &self,
        sessions: &Sessions,
        settings: &UpkeepSettings<R>,
    ) -> ScheduledTask<
        impl Fn() -> Duration + Send + Sync + 'static,
        impl Fn() -> BoxFuture<'static, ScheduledRunOutcome> + Send + Sync + 'static,
    > {
        let (flows, sessions) = (self.clone(), sessions.clone());
        settings.task(NAME, "Account upkeep", move || {
            let (flows, sessions) = (flows.clone(), sessions.clone());
            async move {
                let mut steps = UpkeepSteps::default();
                steps.record(
                    "ended sessions and pending sign-ins",
                    "sessions",
                    sessions.delete_expired(UPKEEP_BATCH).await,
                );
                steps.record(
                    "expired verification links",
                    "verification_tokens",
                    flows.inner.tokens.delete_expired(UPKEEP_BATCH).await,
                );
                steps.record(
                    "free allowance slots",
                    "allowance_slots",
                    flows.inner.cooldowns.delete_expired(UPKEEP_BATCH).await,
                );
                steps.record(
                    "unactivated registrations and their names",
                    "unactivated",
                    flows.delete_unactivated(UPKEEP_BATCH).await.map(|removed| {
                        removed
                            .accounts
                            .saturating_add(removed.holds)
                            .saturating_add(removed.placeholders)
                    }),
                );
                // What it queued is logged; the summary counts deletions only.
                steps.record(
                    "account purges",
                    "account_purge",
                    flows.reconcile_purges().await.map(|_queued| 0),
                );
                steps.outcome()
            }
            .boxed()
        })
    }
}
