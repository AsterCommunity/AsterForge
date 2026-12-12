//! How one tick of a scheduled task gets its claim: the catalog ensure, the claim and what they
//! log.

use aster_forge_logging::FailureEdge;
use aster_forge_utils::numbers::duration_to_u64_millis_saturating;

use super::{
    ScheduledPeriodicTask, ScheduledTaskCatalogEntry, ScheduledTaskClaim,
    ScheduledTaskClaimRequest, ScheduledTaskStore,
};

/// A tick that ends before its claim is decided: a store call failed (logged), or the runtime was
/// cancelled.
#[derive(Debug)]
pub(super) struct TickEnded;

/// This tick's claim, if the task is due.
///
/// The catalog row is ensured once per runner (`catalogued`), not on every tick (#449). A later
/// declined claim may mean that the row is gone, so it is ensured again then, and claimed at once
/// if it was.
///
/// The runtime may be cancelled (lease deadline or shutdown) during a store call: it then takes no
/// claim it cannot run, and a claim that was already declined still ends the tick as declined.
#[expect(
    clippy::future_not_send,
    reason = "generic: the future is `Send` when the product's types and callbacks are, which the caller chooses"
)]
pub(super) async fn claim_firing<Name, State, Store, IntervalFn, TaskFn, PanicFn, RecordFn>(
    task: &ScheduledPeriodicTask<Name, State, Store, IntervalFn, TaskFn, PanicFn, RecordFn>,
    catalogued: &mut bool,
    tick_failures: &FailureEdge,
) -> Result<Option<ScheduledTaskClaim>, TickEnded>
where
    Store: ScheduledTaskStore,
{
    let first = !*catalogued;
    if first {
        ensure_catalogued(task, tick_failures).await?;
        *catalogued = true;
        if task.shutdown_token.is_cancelled() {
            return Err(TickEnded);
        }
    }
    let mut claim = try_claim(task, tick_failures).await?;
    if claim.is_none()
        && !first
        && !task.shutdown_token.is_cancelled()
        && ensure_catalogued(task, tick_failures).await?
        && !task.shutdown_token.is_cancelled()
    {
        claim = try_claim(task, tick_failures).await?;
    }
    log_tick_recovery(tick_failures);
    if claim.is_some() {
        aster_forge_logging::debug!(
            decision = "acquired",
            claim_ttl_ms = duration_to_u64_millis_saturating(task.claim_ttl),
            "scheduled task claimed"
        );
    } else {
        aster_forge_logging::debug!(
            decision = "declined",
            "scheduled task not claimed: not due, or another runtime holds a fresh claim"
        );
    }
    Ok(claim)
}

/// Ensures the task's catalog row: whether it was missing.
#[expect(
    clippy::future_not_send,
    reason = "generic: the future is `Send` when the product's types and callbacks are, which the caller chooses"
)]
async fn ensure_catalogued<Name, State, Store, IntervalFn, TaskFn, PanicFn, RecordFn>(
    task: &ScheduledPeriodicTask<Name, State, Store, IntervalFn, TaskFn, PanicFn, RecordFn>,
    tick_failures: &FailureEdge,
) -> Result<bool, TickEnded>
where
    Store: ScheduledTaskStore,
{
    task.store
        .ensure_scheduled_task(ScheduledTaskCatalogEntry {
            key: &task.key,
            display_name: task.display_name,
        })
        .await
        .map_err(|error| {
            log_tick_failure(tick_failures, "ensure_catalog", &error);
            TickEnded
        })
}

#[expect(
    clippy::future_not_send,
    reason = "generic: the future is `Send` when the product's types and callbacks are, which the caller chooses"
)]
async fn try_claim<Name, State, Store, IntervalFn, TaskFn, PanicFn, RecordFn>(
    task: &ScheduledPeriodicTask<Name, State, Store, IntervalFn, TaskFn, PanicFn, RecordFn>,
    tick_failures: &FailureEdge,
) -> Result<Option<ScheduledTaskClaim>, TickEnded>
where
    Store: ScheduledTaskStore,
{
    task.store
        .claim_scheduled_task(ScheduledTaskClaimRequest {
            key: &task.key,
            owner_id: &task.owner_id,
            claim_ttl: task.claim_ttl,
        })
        .await
        .map_err(|error| {
            log_tick_failure(tick_failures, "claim", &error);
            TickEnded
        })
}

/// Logs a failed store call of a scheduled task tick, edge-triggered (#294 P3): the first of a
/// run at WARN, repeats at DEBUG. `operation` is `"ensure_catalog"` or `"claim"`.
fn log_tick_failure(
    tick_failures: &FailureEdge,
    operation: &'static str,
    error: &(dyn std::error::Error + 'static),
) {
    if tick_failures.failed() == aster_forge_logging::FailureRun::Started {
        aster_forge_logging::warn!(
            operation,
            error,
            "scheduled task tick failed; retrying next tick"
        );
    } else {
        aster_forge_logging::debug!(
            operation,
            error,
            "scheduled task tick failed; retrying next tick"
        );
    }
}

/// Logs the end of a scheduled task's failure run at INFO, once.
fn log_tick_recovery(tick_failures: &FailureEdge) {
    if tick_failures.recovered() == aster_forge_logging::Recovery::RunEnded {
        aster_forge_logging::info!("scheduled task store calls recovered");
    }
}

#[cfg(test)]
mod tests;
