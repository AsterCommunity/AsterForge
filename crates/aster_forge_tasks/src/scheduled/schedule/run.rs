//! One scheduled periodic task: its configuration ([`ScheduledPeriodicTask`]), its runner
//! ([`run_scheduled_periodic_task`]) and its claim renewal.

use std::future::Future;
use std::time::Duration;

use aster_forge_logging::{FailureEdge, Instrument};
use aster_forge_utils::numbers::duration_to_u64_millis_saturating;
use chrono::{DateTime, Utc};
use futures::FutureExt;
use tokio_util::sync::CancellationToken;

use aster_forge_utils::id::RuntimeId;

use super::claim::claim_firing;
use super::{
    ScheduledTaskClaim, ScheduledTaskClaimRenewal, ScheduledTaskCompletion, ScheduledTaskStore,
};
use crate::runtime::loops::panic_payload_message;
use crate::runtime::loops::periodic_sleep_duration;
use crate::{RecordedTaskHooks, ScheduledTaskKey};

/// Configuration for one scheduled periodic runtime task worker.
pub(crate) struct ScheduledPeriodicTask<Name, State, Store, IntervalFn, TaskFn, PanicFn, RecordFn> {
    /// Product task identifier.
    pub name: Name,
    /// The task's namespace and name in the scheduled task catalog.
    pub key: ScheduledTaskKey,
    /// Operator-facing display name.
    pub display_name: &'static str,
    /// This process's runtime id.
    pub owner_id: RuntimeId,
    /// Claim TTL used to recover from crashed workers.
    pub claim_ttl: Duration,
    /// Reads the latest product-configured interval.
    pub interval_fn: IntervalFn,
    /// Optional upper bound for positive jitter.
    pub jitter_cap: Option<Duration>,
    /// Shared shutdown token.
    pub shutdown_token: CancellationToken,
    /// Product runtime state passed to callbacks.
    pub state: State,
    /// Scheduled task store; its [`ScheduledTaskStore::clock`] dates the body's start and finish.
    pub store: Store,
    /// Product callbacks for execution, panic conversion, and recording.
    pub hooks: RecordedTaskHooks<TaskFn, PanicFn, RecordFn>,
}

/// Runs a scheduled periodic task until shutdown.
///
/// Unlike [`crate::run_periodic_task`], this runner first claims a due catalog row. If the row is
/// not due, or another process owns a fresh claim, the worker skips that iteration. Successful and
/// failed task outcomes both complete the claim and advance `next_run_at`; crashes and process
/// exits before completion are recovered by claim expiry.
///
/// While the task body runs, a renewal loop extends the claim at
/// [`scheduled_claim_renew_interval`] ticks, so a task that outlives `claim_ttl` is not reclaimed
/// and executed twice by another runtime. Renewal failures never abort the task body: a lost
/// claim only stops the renewal loop, and completion still guards on ownership.
#[expect(
    clippy::future_not_send,
    reason = "generic: the future is `Send` when the product's types and callbacks are, which the caller chooses"
)]
pub(crate) async fn run_scheduled_periodic_task<
    Name,
    State,
    Store,
    IntervalFn,
    TaskFn,
    TaskFut,
    PanicFn,
    RecordFn,
    RecordFut,
    Outcome,
>(
    task: ScheduledPeriodicTask<Name, State, Store, IntervalFn, TaskFn, PanicFn, RecordFn>,
) where
    Name: Copy + Send + 'static,
    State: Clone + Send + Sync + 'static,
    Store: ScheduledTaskStore,
    IntervalFn: Fn(&State) -> Duration + Send + Sync + 'static,
    TaskFn: Fn(State) -> TaskFut + Send + Sync + 'static,
    TaskFut: Future<Output = Outcome> + Send + 'static,
    PanicFn: Fn(String) -> Outcome + Send + Sync + 'static,
    RecordFn: Fn(State, Name, ScheduledTaskClaim, DateTime<Utc>, DateTime<Utc>, Outcome) -> RecordFut
        + Send
        + Sync
        + 'static,
    RecordFut: Future<Output = ()> + Send + 'static,
    Outcome: Send + 'static,
{
    if task.shutdown_token.is_cancelled() {
        return;
    }

    // One failure run per task: a store outage fails every tick until it ends (#294 P3).
    let tick_failures = FailureEdge::new();
    let clock_failures = FailureEdge::new();
    let mut catalogued = false;
    run_scheduled_periodic_iteration(&task, &mut catalogued, &tick_failures, &clock_failures)
        .instrument(aster_forge_logging::span!(
            INFO,
            "scheduled_task",
            task = task.key.name().as_str()
        ))
        .await;

    loop {
        let sleep_duration =
            periodic_sleep_duration((task.interval_fn)(&task.state), task.jitter_cap);
        tokio::select! {
            biased;
            () = task.shutdown_token.cancelled() => break,
            () = tokio::time::sleep(sleep_duration) => {}
        }

        if task.shutdown_token.is_cancelled() {
            break;
        }

        run_scheduled_periodic_iteration(&task, &mut catalogued, &tick_failures, &clock_failures)
            .instrument(aster_forge_logging::span!(
                INFO,
                "scheduled_task",
                task = task.key.name().as_str()
            ))
            .await;
    }
}

/// Derives the claim renewal tick from the claim TTL.
///
/// Renewing three times per TTL window means two consecutive missed ticks still
/// leave one renewal before expiry. The floor keeps `tokio::time::interval`
/// away from a zero period for pathological TTLs.
#[must_use]
#[expect(
    clippy::arithmetic_side_effects,
    reason = "a `Duration` divided by a nonzero constant cannot panic"
)]
pub(crate) fn scheduled_claim_renew_interval(claim_ttl: Duration) -> Duration {
    (claim_ttl / 3).max(Duration::from_millis(10))
}

/// Renews one owned scheduled task claim until stopped or the claim is lost.
///
/// Mirrors the background task heartbeat loop: `Ok(false)` means the ownership
/// predicate no longer matches (another runtime reclaimed the firing), so the
/// loop stops; `Err(_)` is logged and retried on the next tick. The loop never
/// aborts the running task body — completion still guards on ownership.
pub(crate) async fn run_scheduled_claim_renewal_loop<Store>(
    store: Store,
    claim: ScheduledTaskClaim,
    claim_ttl: Duration,
    interval: Duration,
    stop_token: CancellationToken,
) where
    Store: ScheduledTaskStore,
{
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;

    loop {
        tokio::select! {
            () = stop_token.cancelled() => return,
            _ = ticker.tick() => {
                let renewal = ScheduledTaskClaimRenewal {
                    claim: &claim,
                    claim_ttl,
                };
                let result = tokio::select! {
                    () = stop_token.cancelled() => return,
                    result = store.renew_scheduled_task_claim(renewal) => result,
                };

                match result {
                    Ok(true) => {}
                    Ok(false) => {
                        aster_forge_logging::warn!(
                            task = claim.key.name().as_str(),
                            "scheduled task claim lost; stopping claim renewal"
                        );
                        return;
                    }
                    Err(error) => {
                        aster_forge_logging::warn!(
                            task = claim.key.name().as_str(),
                            error = &error as &dyn std::error::Error,
                            "scheduled task claim renewal failed; retrying next tick"
                        );
                    }
                }
            }
        }
    }
}

#[expect(
    clippy::future_not_send,
    reason = "generic: the future is `Send` when the product's types and callbacks are, which the caller chooses"
)]
async fn run_scheduled_periodic_iteration<
    Name,
    State,
    Store,
    IntervalFn,
    TaskFn,
    TaskFut,
    PanicFn,
    RecordFn,
    RecordFut,
    Outcome,
>(
    task: &ScheduledPeriodicTask<Name, State, Store, IntervalFn, TaskFn, PanicFn, RecordFn>,
    catalogued: &mut bool,
    tick_failures: &FailureEdge,
    clock_failures: &FailureEdge,
) where
    Name: Copy + Send + 'static,
    State: Clone + Send + Sync + 'static,
    Store: ScheduledTaskStore,
    IntervalFn: Fn(&State) -> Duration + Send + Sync + 'static,
    TaskFn: Fn(State) -> TaskFut + Send + Sync + 'static,
    TaskFut: Future<Output = Outcome> + Send + 'static,
    PanicFn: Fn(String) -> Outcome + Send + Sync + 'static,
    RecordFn: Fn(State, Name, ScheduledTaskClaim, DateTime<Utc>, DateTime<Utc>, Outcome) -> RecordFut
        + Send
        + Sync
        + 'static,
    RecordFut: Future<Output = ()> + Send + 'static,
    Outcome: Send + 'static,
{
    let Ok(Some(claim)) = claim_firing(task, catalogued, tick_failures).await else {
        return;
    };

    // The claim call may have outlived the lease's local deadline (or the
    // process began shutting down). Do not start the body then; give the
    // firing back so the next leader can claim it without waiting for the
    // claim to expire.
    if task.shutdown_token.is_cancelled() {
        match task.store.release_scheduled_task_claim(&claim).await {
            Ok(true) => aster_forge_logging::debug!(
                "scheduled task claimed after its runtime was cancelled; claim released"
            ),
            Ok(false) => aster_forge_logging::warn!(
                "scheduled task claim was not released because ownership changed"
            ),
            Err(error) => aster_forge_logging::warn!(
                error = &error as &dyn std::error::Error,
                "failed to release a scheduled task claim; it expires after its TTL"
            ),
        }
        return;
    }

    let renewal_stop = task.shutdown_token.child_token();
    let renewal_handle = tokio::spawn(run_scheduled_claim_renewal_loop(
        task.store.clone(),
        claim.clone(),
        task.claim_ttl,
        scheduled_claim_renew_interval(task.claim_ttl),
        renewal_stop.clone(),
    ));

    let started_at = crate::runtime::loops::measured(task.store.clock(), clock_failures, "start");
    let started = std::time::Instant::now();
    let outcome = match std::panic::AssertUnwindSafe((task.hooks.task_fn)(task.state.clone()))
        .catch_unwind()
        .await
    {
        Ok(outcome) => outcome,
        Err(panic) => {
            let panic_message = panic_payload_message(&panic);
            aster_forge_logging::error!("scheduled task panicked");
            (task.hooks.panic_outcome)(panic_message)
        }
    };
    let finished_at = crate::runtime::loops::measured(task.store.clock(), clock_failures, "finish");

    renewal_stop.cancel();
    if let Err(error) = renewal_handle.await {
        aster_forge_logging::warn!(
            error = &error as &dyn std::error::Error,
            "scheduled task claim renewal worker stopped unexpectedly"
        );
    }
    // An unreadable clock is logged by `measured`. Without a finish there is no time to complete
    // the firing with, so its claim expires after its TTL; without a start only the outcome goes
    // unrecorded, and the firing still completes, so it does not run twice.
    let Some(finished_at) = finished_at else {
        return;
    };
    if let Some(started_at) = started_at {
        let record_result = std::panic::AssertUnwindSafe((task.hooks.record_outcome)(
            task.state.clone(),
            task.name,
            claim.clone(),
            started_at,
            finished_at,
            outcome,
        ))
        .catch_unwind()
        .await;
        if record_result.is_err() {
            aster_forge_logging::error!("scheduled task outcome recorder panicked");
            return;
        }
    }

    let interval = (task.interval_fn)(&task.state);
    match task
        .store
        .complete_scheduled_task(ScheduledTaskCompletion {
            claim,
            finished_at,
            interval,
        })
        .await
    {
        Ok(true) => {
            aster_forge_logging::debug!(
                decision = "completed",
                interval_ms = duration_to_u64_millis_saturating(interval),
                elapsed_ms = duration_to_u64_millis_saturating(started.elapsed()),
                "scheduled task completed"
            );
        }
        Ok(false) => {
            aster_forge_logging::warn!(
                "scheduled task claim was not completed because ownership changed"
            );
        }
        Err(error) => {
            aster_forge_logging::warn!(
                error = &error as &dyn std::error::Error,
                "failed to complete scheduled task claim"
            );
        }
    }
}
