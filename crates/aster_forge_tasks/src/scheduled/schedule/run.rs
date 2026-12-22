//! One scheduled periodic task: its configuration ([`ScheduledPeriodicTask`]), its runner
//! ([`run_scheduled_periodic_task`]) and its claim renewal.

use std::future::Future;
use std::time::{Duration, Instant};

use aster_forge_logging::{FailureEdge, Instrument};
use aster_forge_runtime::FencedWrite;
use aster_forge_utils::numbers::duration_to_u64_millis_saturating;
use chrono::{DateTime, TimeDelta, Utc};
use futures::FutureExt;
use tokio_util::sync::CancellationToken;

use aster_forge_utils::id::RuntimeId;

use super::claim::claim_firing;
use super::{
    ScheduledTaskClaim, ScheduledTaskClaimRenewal, ScheduledTaskCompletion, ScheduledTaskStore,
};
use crate::runtime::loops::periodic_sleep_duration;
use crate::{ScheduledRunOutcome, ScheduledTaskKey};

/// The stable code of a run whose body panicked.
pub(crate) const PANIC_CODE: &str = "panic";
/// The operator text of a run whose body panicked: Forge's own, never the payload, which may
/// hold anything the body formatted.
const PANIC_TEXT: &str = "the task panicked";

/// The shortest interval a scheduled task runs at: a zero interval from a configuration mistake
/// would claim the firing again at once, on every instance's store.
pub(crate) const MIN_SCHEDULED_INTERVAL: Duration = Duration::from_secs(1);
/// The shortest scheduled task claim TTL a leased group accepts: a shorter one expires before
/// the renewal loop's first tick, and a zero one never claims at all.
pub(crate) const MIN_SCHEDULED_CLAIM_TTL: Duration = Duration::from_secs(1);
/// The longest interval a scheduled task runs at: a year, far below what the store can add to
/// its reading before `next_run_at` passes the latest storable time.
pub(crate) const MAX_SCHEDULED_INTERVAL: Duration = Duration::from_hours(366 * 24);

/// Configuration for one scheduled periodic runtime task worker.
pub(crate) struct ScheduledPeriodicTask<Store, Interval, Run> {
    /// The task's namespace and name in the scheduled task catalog.
    pub key: ScheduledTaskKey,
    /// Operator-facing display name.
    pub display_name: &'static str,
    /// This process's runtime id.
    pub owner_id: RuntimeId,
    /// Claim TTL used to recover from crashed workers.
    pub claim_ttl: Duration,
    /// Reads the latest configured interval.
    pub interval: Interval,
    /// Optional upper bound for positive jitter.
    pub jitter_cap: Option<Duration>,
    /// Shared shutdown token.
    pub shutdown_token: CancellationToken,
    /// Scheduled task store; its [`ScheduledTaskStore::clock`] dates each run.
    pub store: Store,
    /// The body.
    pub run: Run,
}

impl<Store, Interval: Fn() -> Duration, Run> ScheduledPeriodicTask<Store, Interval, Run> {
    /// The task's interval as configured now, within [`MIN_SCHEDULED_INTERVAL`] and
    /// [`MAX_SCHEDULED_INTERVAL`]: read once per run, the one value the completion schedules
    /// with and the runner sleeps for.
    fn interval_now(&self) -> Duration {
        (self.interval)().clamp(MIN_SCHEDULED_INTERVAL, MAX_SCHEDULED_INTERVAL)
    }
}

/// Runs a scheduled periodic task until shutdown.
///
/// Unlike [`crate::run_periodic_task`], this runner first claims a due catalog row. If the row is
/// not due, or another process owns a fresh claim, the worker skips that iteration. Every run,
/// whatever its outcome (a panic is `Failed`), completes the claim with that outcome, which the
/// store keeps as the task's run status, and advances `next_run_at`; crashes and process exits
/// before completion are recovered by claim expiry.
///
/// While the task body runs, a renewal loop extends the claim at
/// [`scheduled_claim_renew_interval`] ticks. A successful renewal moves the claim's expiry to
/// its own reading plus `claim_ttl`; after two consecutive failed renewals the next tick falls
/// at the original expiry (or later, since a missed tick is delayed rather than burst), so
/// another runtime can reclaim the firing and run the body beside this one until the old body
/// ends. The completion fence keeps a single recorded outcome: the old body's completion is
/// [`FencedWrite::Fenced`] and writes nothing. Renewal failures never abort the task body: a
/// lost claim only stops the renewal loop, and completion still guards on ownership. The
/// runtime's cancellation (a shutdown, a lost lease) does: the body is dropped at its next await
/// and the claim released, so the firing runs again on the next leader.
pub(crate) async fn run_scheduled_periodic_task<Store, Interval, Run, RunFut>(
    task: ScheduledPeriodicTask<Store, Interval, Run>,
) where
    Store: ScheduledTaskStore,
    Interval: Fn() -> Duration + Send + Sync + 'static,
    Run: Fn() -> RunFut + Send + Sync + 'static,
    RunFut: Future<Output = ScheduledRunOutcome> + Send + 'static,
{
    if task.shutdown_token.is_cancelled() {
        return;
    }

    // One failure run per task: a store outage fails every tick until it ends (#294 P3).
    let tick_failures = FailureEdge::new();
    let clock_failures = FailureEdge::new();
    let mut catalogued = false;
    let mut interval =
        run_scheduled_periodic_iteration(&task, &mut catalogued, &tick_failures, &clock_failures)
            .instrument(aster_forge_logging::span!(
                INFO,
                "scheduled_task",
                task = task.key.name().as_str()
            ))
            .await;

    loop {
        let sleep_duration = periodic_sleep_duration(interval, task.jitter_cap);
        tokio::select! {
            biased;
            () = task.shutdown_token.cancelled() => break,
            () = tokio::time::sleep(sleep_duration) => {}
        }

        if task.shutdown_token.is_cancelled() {
            break;
        }

        interval = run_scheduled_periodic_iteration(
            &task,
            &mut catalogued,
            &tick_failures,
            &clock_failures,
        )
        .instrument(aster_forge_logging::span!(
            INFO,
            "scheduled_task",
            task = task.key.name().as_str()
        ))
        .await;
    }
}

/// Derives the claim renewal tick from the claim TTL: one third.
///
/// Ticks fall at `TTL/3`, `2·TTL/3` and `TTL`. A successful renewal moves the claim's expiry to
/// its own reading plus `TTL`, so the claim normally stays renewed; after two consecutive failed
/// renewals, however, the third tick falls at the original expiry, where a takeover can race it
/// (a delayed tick shifts later under [`tokio::time::MissedTickBehavior::Delay`], never earlier).
/// The floor keeps `tokio::time::interval` away from a zero period for pathological TTLs.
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
/// Mirrors the background task heartbeat loop: [`FencedWrite::Fenced`] means the ownership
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
                    Ok(FencedWrite::Applied) => {}
                    Ok(FencedWrite::Fenced) => {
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

async fn run_scheduled_periodic_iteration<Store, Interval, Run, RunFut>(
    task: &ScheduledPeriodicTask<Store, Interval, Run>,
    catalogued: &mut bool,
    tick_failures: &FailureEdge,
    clock_failures: &FailureEdge,
) -> Duration
where
    Store: ScheduledTaskStore,
    Interval: Fn() -> Duration + Send + Sync + 'static,
    Run: Fn() -> RunFut + Send + Sync + 'static,
    RunFut: Future<Output = ScheduledRunOutcome> + Send + 'static,
{
    let Ok(Some(claim)) = claim_firing(task, catalogued, tick_failures).await else {
        return task.interval_now();
    };

    // The claim call may have outlived the lease's local deadline (or the
    // process began shutting down). Do not start the body then; give the
    // firing back so the next leader can claim it without waiting for the
    // claim to expire.
    if task.shutdown_token.is_cancelled() {
        release_claim(
            &task.store,
            &claim,
            "claimed after its runtime was cancelled",
        )
        .await;
        return task.interval_now();
    }

    let renewal_stop = task.shutdown_token.child_token();
    let renewal_handle = tokio::spawn(run_scheduled_claim_renewal_loop(
        task.store.clone(),
        claim.clone(),
        task.claim_ttl,
        scheduled_claim_renew_interval(task.claim_ttl),
        renewal_stop.clone(),
    ));

    let started = Instant::now();
    // The body stops with its runtime (a shutdown, a lost lease): it is dropped at its next
    // await, so a long body (an upkeep catching up) neither outlasts the shutdown grace nor works
    // beside the next leader. What it committed stays; its firing is given back, unrecorded, for
    // the next leader to run again. A body that has finished wins over a cancellation.
    let body = std::panic::AssertUnwindSafe((task.run)()).catch_unwind();
    let outcome = tokio::select! {
        biased;
        outcome = body => match outcome {
            Ok(outcome) => outcome,
            Err(_payload) => {
                aster_forge_logging::error!(error_kind = "panic", "scheduled task panicked");
                ScheduledRunOutcome::Failed {
                    code: PANIC_CODE,
                    text: PANIC_TEXT.to_owned(),
                }
            }
        },
        () = task.shutdown_token.cancelled() => {
            renewal_stop.cancel();
            if let Err(error) = renewal_handle.await {
                aster_forge_logging::warn!(
                    error = &error as &dyn std::error::Error,
                    "scheduled task claim renewal worker stopped unexpectedly"
                );
            }
            release_claim(&task.store, &claim, "stopped with its runtime").await;
            return task.interval_now();
        }
    };
    let elapsed = started.elapsed();
    let finished_at = crate::runtime::loops::measured(task.store.clock(), clock_failures, "finish");

    renewal_stop.cancel();
    if let Err(error) = renewal_handle.await {
        aster_forge_logging::warn!(
            error = &error as &dyn std::error::Error,
            "scheduled task claim renewal worker stopped unexpectedly"
        );
    }
    // An unreadable clock is logged by `measured`. Without a finish there is no time to complete
    // the firing with, so its claim expires after its TTL and the firing runs again.
    let interval = task.interval_now();
    let Some(finished_at) = finished_at else {
        return interval;
    };

    match task
        .store
        .complete_scheduled_task(ScheduledTaskCompletion {
            claim,
            outcome,
            started_at: started_at(finished_at, elapsed),
            finished_at,
            interval,
        })
        .await
    {
        Ok(FencedWrite::Applied) => {
            aster_forge_logging::debug!(
                decision = "completed",
                interval_ms = duration_to_u64_millis_saturating(interval),
                elapsed_ms = duration_to_u64_millis_saturating(elapsed),
                "scheduled task completed"
            );
        }
        Ok(FencedWrite::Fenced) => {
            aster_forge_logging::warn!(
                "scheduled task claim was not completed because ownership changed; its outcome \
                 is not recorded"
            );
        }
        Err(error) => {
            aster_forge_logging::warn!(
                error = &error as &dyn std::error::Error,
                "failed to complete scheduled task claim; it expires after its TTL"
            );
        }
    }
    interval
}

/// Gives `claim`'s firing back (its body never ran, or stopped with its runtime: `why`), so the
/// next leader claims it without waiting for the claim to expire.
async fn release_claim<Store: ScheduledTaskStore>(
    store: &Store,
    claim: &ScheduledTaskClaim,
    why: &'static str,
) {
    match store.release_scheduled_task_claim(claim).await {
        Ok(FencedWrite::Applied) => {
            aster_forge_logging::debug!(why, "scheduled task claim released");
        }
        Ok(FencedWrite::Fenced) => aster_forge_logging::warn!(
            why,
            "scheduled task claim was not released because ownership changed"
        ),
        Err(error) => aster_forge_logging::warn!(
            why,
            error = &error as &dyn std::error::Error,
            "failed to release a scheduled task claim; it expires after its TTL"
        ),
    }
}

/// When a body that ran for `elapsed` and finished at `finished_at` started: in whole
/// microseconds (the stored precision); `finished_at` itself for a duration no timestamp spans.
fn started_at(finished_at: DateTime<Utc>, elapsed: Duration) -> DateTime<Utc> {
    i64::try_from(elapsed.as_micros())
        .ok()
        .map(TimeDelta::microseconds)
        .and_then(|elapsed| finished_at.checked_sub_signed(elapsed))
        .unwrap_or(finished_at)
}
