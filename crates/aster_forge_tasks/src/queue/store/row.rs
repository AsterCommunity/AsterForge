//! A stored task row and its lifecycle state: the one decoding of the status, token, lease and
//! failure columns into a [`TaskState`], and the one encoding of a [`TaskState`] into them.

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Expr, SimpleExpr};
use sea_orm::{ColumnTrait as _, Condition};

use super::TaskStoreError;
use super::entity::task::{Column, Model};
use crate::{ProcessingToken, TaskFailureRetry, TaskLifecycleState, TaskPhase, TaskState};

/// A task row as read, with the lifecycle state its columns hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StoredTask {
    /// The row as stored.
    pub(crate) row: Model,
    /// Its lifecycle state.
    pub(crate) state: TaskState,
}

impl StoredTask {
    /// Decodes `row`'s lifecycle columns.
    ///
    /// A `processing` or `canceling` row without a lease is one imported from a product table
    /// whose worker stopped before the adoption's hard cutover: its lease counts as ended (the
    /// Unix epoch), so a consumer reclaims it at once. A finished row without a finish time
    /// finished when it was last written (`updated_at`), and a failed row without a retry
    /// decision allows none.
    ///
    /// # Errors
    ///
    /// The [`UndecodableTask`] of a status no Forge version writes, a negative attempt count or an
    /// unknown retry decision: a value written outside the store.
    pub(crate) fn decode(row: Model) -> std::result::Result<Self, UndecodableTask> {
        let corrupt = |column: &'static str| UndecodableTask { id: row.id, column };
        let lease = row.lease_expires_at.unwrap_or(DateTime::UNIX_EPOCH);
        let finished_at = row.finished_at.unwrap_or(row.updated_at);
        let phase = match parse_status(&row.status).ok_or_else(|| corrupt("status"))? {
            TaskLifecycleState::Pending => TaskPhase::Pending {
                due: row.next_run_at,
            },
            TaskLifecycleState::Retry => TaskPhase::Retry {
                due: row.next_run_at,
            },
            TaskLifecycleState::Processing => TaskPhase::Processing {
                lease_expires_at: lease,
            },
            TaskLifecycleState::Canceling => TaskPhase::Canceling {
                lease_expires_at: lease,
            },
            TaskLifecycleState::Succeeded => TaskPhase::Succeeded { finished_at },
            TaskLifecycleState::Failed => TaskPhase::Failed {
                finished_at,
                retry: match row.failure_retry.as_deref() {
                    Some("manual") => TaskFailureRetry::Manual,
                    Some("never") | None => TaskFailureRetry::Never,
                    Some(_) => return Err(corrupt("failure_retry")),
                },
            },
            TaskLifecycleState::Canceled => TaskPhase::Canceled { finished_at },
        };
        let attempts =
            u32::try_from(row.attempt_count).map_err(|_negative| corrupt("attempt_count"))?;
        let state = TaskState {
            phase,
            token: ProcessingToken::new(row.processing_token),
            attempts,
        };
        Ok(Self { row, state })
    }
}

/// A task whose `column` holds a value no Forge version writes (written outside the store). Claims
/// and purges never select it ([`decodable`]); a listing reports it beside the tasks; a read of
/// it alone fails with [`TaskStoreError::CorruptRow`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UndecodableTask {
    /// The task.
    pub(crate) id: i64,
    /// The column.
    pub(crate) column: &'static str,
}

impl From<UndecodableTask> for TaskStoreError {
    fn from(task: UndecodableTask) -> Self {
        Self::CorruptRow {
            id: task.id,
            column: task.column,
        }
    }
}

/// The rows [`StoredTask::decode`] accepts, as a SQL condition: a status some Forge version writes,
/// an attempt count that is not negative, and a failed task's retry decision `manual`, `never` or
/// none. Claims and purges select only these, so a row written outside the store is never in
/// their way (no list of excluded ids, no slot spent on it), and a row repaired in place is
/// selected again by the next claim or purge. A test keeps it in step with [`StoredTask::decode`].
pub(crate) fn decodable() -> Condition {
    let failed = status_str(TaskLifecycleState::Failed);
    Condition::all()
        .add(Column::Status.is_in(TaskLifecycleState::ALL.map(status_str)))
        .add(Column::AttemptCount.gte(0))
        .add(
            Condition::any()
                .add(Column::Status.ne(failed))
                .add(Column::FailureRetry.is_null())
                .add(Column::FailureRetry.is_in([
                    TaskFailureRetry::Manual.as_str(),
                    TaskFailureRetry::Never.as_str(),
                ])),
        )
}

/// The stored wire value of `status`: the values both products' tables already hold.
pub(crate) const fn status_str(status: TaskLifecycleState) -> &'static str {
    match status {
        TaskLifecycleState::Pending => "pending",
        TaskLifecycleState::Processing => "processing",
        TaskLifecycleState::Canceling => "canceling",
        TaskLifecycleState::Retry => "retry",
        TaskLifecycleState::Succeeded => "succeeded",
        TaskLifecycleState::Failed => "failed",
        TaskLifecycleState::Canceled => "canceled",
    }
}

/// The status a stored wire value names.
fn parse_status(value: &str) -> Option<TaskLifecycleState> {
    TaskLifecycleState::ALL
        .into_iter()
        .find(|status| status_str(*status) == value)
}

/// The column values that hold `state`, and the row's `updated_at`, for one `UPDATE` by id.
/// Every lifecycle column is written, so the row holds exactly `state` afterwards: a lease only
/// while a worker holds the task, a finish time and retry decision only once it ended.
pub(crate) fn state_columns(state: &TaskState, now: DateTime<Utc>) -> Vec<(Column, SimpleExpr)> {
    let none = Expr::value(Option::<DateTime<Utc>>::None);
    let (lease, finished, retry) = match state.phase {
        TaskPhase::Pending { .. } | TaskPhase::Retry { .. } => (none.clone(), none, None),
        TaskPhase::Processing { lease_expires_at } | TaskPhase::Canceling { lease_expires_at } => {
            (Expr::value(Some(lease_expires_at)), none, None)
        }
        TaskPhase::Succeeded { finished_at } | TaskPhase::Canceled { finished_at } => {
            (none, Expr::value(Some(finished_at)), None)
        }
        TaskPhase::Failed { finished_at, retry } => {
            (none, Expr::value(Some(finished_at)), Some(retry.as_str()))
        }
    };
    let mut columns = vec![
        (
            Column::Status,
            Expr::value(status_str(state.phase.status())),
        ),
        (Column::ProcessingToken, Expr::value(state.token.get())),
        (
            Column::AttemptCount,
            Expr::value(attempt_column(state.attempts)),
        ),
        (Column::LeaseExpiresAt, lease),
        (Column::FinishedAt, finished),
        (Column::FailureRetry, Expr::value(retry)),
        (Column::UpdatedAt, Expr::value(now)),
    ];
    // A queued task's due time; a held or finished task keeps the last one.
    if let TaskPhase::Pending { due } | TaskPhase::Retry { due } = state.phase {
        columns.push((Column::NextRunAt, Expr::value(due)));
    }
    columns
}

/// The attempt count as the `int` column holds it. `attempts` grows by one per counted failure
/// from a stored value, so it never passes `i32::MAX` before the budget (at most `u32::MAX`, a
/// product's `NonZeroU32`) ends the task; a budget that large saturates.
fn attempt_column(attempts: u32) -> i32 {
    i32::try_from(attempts).unwrap_or(i32::MAX)
}

/// `row` as it stands after the `UPDATE` of [`state_columns`] and `extra`: the in-memory copy the
/// executor returns instead of reading the row back (#211).
pub(crate) fn written(mut row: Model, state: &TaskState, now: DateTime<Utc>) -> Model {
    status_str(state.phase.status()).clone_into(&mut row.status);
    row.processing_token = state.token.get();
    row.attempt_count = attempt_column(state.attempts);
    row.lease_expires_at = state.phase.lease_expires_at();
    row.finished_at = state.phase.finished_at();
    row.failure_retry = match state.phase {
        TaskPhase::Failed { retry, .. } => Some(retry.as_str().to_owned()),
        TaskPhase::Pending { .. }
        | TaskPhase::Retry { .. }
        | TaskPhase::Processing { .. }
        | TaskPhase::Canceling { .. }
        | TaskPhase::Succeeded { .. }
        | TaskPhase::Canceled { .. } => None,
    };
    if let TaskPhase::Pending { due } | TaskPhase::Retry { due } = state.phase {
        row.next_run_at = due;
    }
    row.updated_at = now;
    row
}
