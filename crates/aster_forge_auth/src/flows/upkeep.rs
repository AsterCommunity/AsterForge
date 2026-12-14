//! The account flows' upkeep (#706): one scheduled task deleting what the auth domain lets
//! expire, so no product schedules these cleanups itself.

use std::time::Duration;

use aster_forge_tasks::{
    ScheduledRunOutcome, ScheduledTask, ScheduledTaskName, UpkeepSettings, UpkeepSteps,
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
    /// deletes, each until it catches up or the run's time budget is spent
    /// ([`UpkeepSteps::drain`]):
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
                steps
                    .drain("ended sessions and pending sign-ins", "sessions", |limit| {
                        sessions.delete_expired(limit)
                    })
                    .await;
                steps
                    .drain(
                        "expired verification links",
                        "verification_tokens",
                        |limit| flows.inner.tokens.delete_expired(limit),
                    )
                    .await;
                steps
                    .drain("free allowance slots", "allowance_slots", |limit| {
                        flows.inner.cooldowns.delete_expired(limit)
                    })
                    .await;
                steps
                    .drain(
                        "unactivated registrations and their names",
                        "unactivated",
                        |limit| {
                            flows.delete_unactivated(limit).map(|removed| {
                                removed.map(|removed| {
                                    removed
                                        .accounts
                                        .saturating_add(removed.holds)
                                        .saturating_add(removed.placeholders)
                                })
                            })
                        },
                    )
                    .await;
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
