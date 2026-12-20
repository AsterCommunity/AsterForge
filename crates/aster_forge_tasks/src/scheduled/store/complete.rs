//! A completion: the run status transition and its events, written under the task's row lock
//! by the claim's fence (#695).

use std::num::NonZeroU32;

use aster_forge_db::clock::TxnClock;
use aster_forge_db::lock::{LockedOne, LockingSelect as _};
use aster_forge_db::transaction::InTransaction;
use aster_forge_db::{DatabaseErrorKind, DbError};
use aster_forge_runtime::FencedWrite;
use aster_forge_utils::text::FreeText;
use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Expr, SimpleExpr};
use sea_orm::{EntityTrait as _, Set};

use super::entity::{Column, ERROR_CODE_WIDTH, Entity, Model, OPERATOR_TEXT_WIDTH, event};
use super::reads::{DEGRADED, FAILED};
use super::{Result, ScheduledTaskStoreError, after, validate_next_run};
use crate::scheduled::schedule::ScheduledTaskCompletion;
use crate::{
    ScheduledHealth, ScheduledRunEvent, ScheduledRunOutcome, ScheduledRunState, ScheduledSeverity,
};

/// Completes `completion` in `txn`: locks the task's row, and when it still holds the claim,
/// reads the clock after the lock (D1), applies the run status transition, writes the row by its
/// primary key and appends the transition's events.
///
/// The event inserts share this transaction on purpose: an event insert that fails rolls the
/// whole completion back, so the row never records a run whose events are missing. The claim
/// then expires after its TTL and the task fires again; event-table trouble therefore shows up
/// as runs that do not advance, not as runs recorded without their events.
pub(super) async fn complete_in(
    txn: &impl InTransaction,
    clock: &TxnClock,
    completion: &ScheduledTaskCompletion,
) -> Result<FencedWrite> {
    let claim = &completion.claim;
    let LockedOne::Found(locked) = Entity::find_by_id(claim.key.id())
        .one_for_update(txn)
        .await
        .map_err(DbError::from)?
    else {
        return Ok(FencedWrite::Fenced);
    };
    let now = clock.now(&locked).map_err(ScheduledTaskStoreError::Clock)?;
    // Test hook: the row is locked and its fence not yet checked.
    aster_forge_db::pause_point!("scheduled_task_complete.locked");
    let row = locked.into_row();
    let holds_claim = row.claim_owner_id.as_deref() == Some(claim.owner_id.as_str())
        && row.last_claimed_at == Some(claim.claimed_at);
    if !holds_claim {
        return Ok(FencedWrite::Fenced);
    }
    let next_run_at =
        after(now, completion.interval).ok_or(ScheduledTaskStoreError::NextRunOverflow)?;
    validate_next_run(claim, next_run_at)?;

    let outcome = &completion.outcome;
    let transition = stored_state(&row).next(outcome, completion.finished_at);
    let mut set: Vec<(Column, SimpleExpr)> = vec![
        (Column::NextRunAt, Expr::value(next_run_at)),
        (Column::ClaimOwnerId, Expr::value(Option::<String>::None)),
        (
            Column::ClaimExpiresAt,
            Expr::value(Option::<DateTime<Utc>>::None),
        ),
        (
            Column::LastFinishedAt,
            Expr::value(Some(completion.finished_at)),
        ),
        (Column::UpdatedAt, Expr::value(now)),
        (
            Column::LastWorkedAt,
            Expr::value(transition.state.last_worked_at),
        ),
    ];
    set.extend(health_columns(transition.state.health, outcome));
    if let ScheduledRunOutcome::Worked { summary } = outcome {
        set.push((Column::LastSummary, Expr::value(Some(text(summary)))));
    }
    let mut update = super::update_one(&row.task_id);
    for (column, value) in set {
        update = update.col_expr(column, value);
    }
    let updated = update.exec(txn).await.map_err(DbError::from)?;
    if updated.rows_affected != 1 {
        return Err(ScheduledTaskStoreError::Database(DbError::Inferred {
            kind: DatabaseErrorKind::SerializationFailure,
            what: "a locked scheduled task row was not written by its primary key",
        }));
    }

    for written in transition.events.iter().flatten() {
        event::Entity::insert(event_row(&row, completion, written))
            .exec_without_returning(txn)
            .await
            .map_err(DbError::from)?;
    }
    Ok(FencedWrite::Applied)
}

/// The run state the row stores. Total: a failure count that is not a positive `u32` (written
/// outside the store) reads as one failure, a severity other than `degraded` as `Failed`, and a
/// count without `failing_since` as healthy, so one odd row never stops its task from
/// completing; the next completion writes it whole.
pub(super) fn stored_state(row: &Model) -> ScheduledRunState {
    let health = match row.failing_since {
        Some(since) => ScheduledHealth::Failing {
            since,
            consecutive: u32::try_from(row.consecutive_failures)
                .ok()
                .and_then(NonZeroU32::new)
                .unwrap_or(NonZeroU32::MIN),
            severity: if row.failure_severity.as_deref() == Some(DEGRADED) {
                ScheduledSeverity::Degraded
            } else {
                ScheduledSeverity::Failed
            },
        },
        None => ScheduledHealth::Healthy,
    };
    ScheduledRunState {
        health,
        last_worked_at: row.last_worked_at,
    }
}

/// The failure columns of `health`: set only while failing, from the run that failed (invariant
/// 7), cleared otherwise.
fn health_columns(
    health: ScheduledHealth,
    outcome: &ScheduledRunOutcome,
) -> [(Column, SimpleExpr); 5] {
    let (consecutive, since, severity, code, message) = match (health, outcome) {
        (
            ScheduledHealth::Failing {
                since,
                consecutive,
                severity,
            },
            ScheduledRunOutcome::Degraded {
                code,
                text: message,
            }
            | ScheduledRunOutcome::Failed {
                code,
                text: message,
            },
        ) => (
            i32::try_from(consecutive.get()).unwrap_or(i32::MAX),
            Some(since),
            Some(severity_name(severity)),
            Some(error_code(code)),
            Some(text(message)),
        ),
        // `next` leaves a task failing only after a degraded or failed run, and healthy otherwise.
        (ScheduledHealth::Failing { .. } | ScheduledHealth::Healthy, _) => {
            (0, None, None, None, None)
        }
    };
    [
        (Column::ConsecutiveFailures, Expr::value(consecutive)),
        (Column::FailingSince, Expr::value(since)),
        (Column::FailureSeverity, Expr::value(severity)),
        (Column::LastErrorCode, Expr::value(code)),
        (Column::LastError, Expr::value(message)),
    ]
}

/// The row of `written`, an event of `completion`'s run on the task `row`.
fn event_row(
    row: &Model,
    completion: &ScheduledTaskCompletion,
    written: &ScheduledRunEvent,
) -> event::ActiveModel {
    let (summary, code, message, failures) = match written {
        ScheduledRunEvent::Worked { summary } => (Some(text(summary)), None, None, None),
        ScheduledRunEvent::Degraded {
            code,
            text: message,
        }
        | ScheduledRunEvent::Failed {
            code,
            text: message,
        } => (None, Some(error_code(code)), Some(text(message)), None),
        ScheduledRunEvent::Recovered { failures } => (
            None,
            None,
            None,
            Some(i32::try_from(failures.get()).unwrap_or(i32::MAX)),
        ),
    };
    event::ActiveModel {
        id: sea_orm::ActiveValue::NotSet,
        namespace: Set(row.namespace.clone()),
        task_name: Set(row.task_name.clone()),
        event: Set(super::reads::stored_name(written).to_owned()),
        started_at: Set(completion.started_at),
        finished_at: Set(completion.finished_at),
        summary: Set(summary),
        error_code: Set(code),
        error: Set(message),
        failures: Set(failures),
    }
}

/// The `failure_severity` column's value for `severity`.
const fn severity_name(severity: ScheduledSeverity) -> &'static str {
    match severity {
        ScheduledSeverity::Degraded => DEGRADED,
        ScheduledSeverity::Failed => FAILED,
    }
}

/// Operator text cut to its column ([`FreeText::chars`]: NUL replaced, cut at a character).
fn text(value: &str) -> String {
    FreeText::chars(value, width(OPERATOR_TEXT_WIDTH)).into_string()
}

fn error_code(code: &str) -> String {
    FreeText::chars(code, width(ERROR_CODE_WIDTH)).into_string()
}

fn width(columns: u32) -> usize {
    usize::try_from(columns).unwrap_or(usize::MAX)
}
