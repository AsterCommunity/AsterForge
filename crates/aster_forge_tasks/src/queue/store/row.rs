//! A stored task row and its lifecycle state: the one decoding of the status, token, lease and
//! failure columns into a [`TaskState`], and the one encoding of a [`TaskState`] into them.

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Alias, Expr, ExprTrait as _, Func, SimpleExpr};
use sea_orm::{Condition, DatabaseBackend};

use super::TaskStoreError;
use super::entity::task::{Column, Entity, Model};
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
    /// Unix epoch), so a consumer reclaims it at once. A failed row without a retry decision
    /// allows none.
    ///
    /// # Errors
    ///
    /// The [`UndecodableTask`] of a status no Forge version writes, an attempt count outside
    /// `0..=i32::MAX`, an unknown retry decision or a finished row without a finish time (the
    /// import fills it; retention could never select the row): a value written outside the store.
    pub(crate) fn decode(row: Model) -> std::result::Result<Self, UndecodableTask> {
        let corrupt = |column: &'static str| UndecodableTask {
            id: row.id,
            column: Some(column),
        };
        let lease = row.lease_expires_at.unwrap_or(DateTime::UNIX_EPOCH);
        let finished = || row.finished_at.ok_or_else(|| corrupt("finished_at"));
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
            TaskLifecycleState::Succeeded => TaskPhase::Succeeded {
                finished_at: finished()?,
            },
            TaskLifecycleState::Failed => TaskPhase::Failed {
                finished_at: finished()?,
                retry: match row.failure_retry.as_deref() {
                    Some("manual") => TaskFailureRetry::Manual,
                    Some("never") | None => TaskFailureRetry::Never,
                    Some(_) => return Err(corrupt("failure_retry")),
                },
            },
            TaskLifecycleState::Canceled => TaskPhase::Canceled {
                finished_at: finished()?,
            },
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

/// A task holding a value no Forge version writes (written outside the store): a value its
/// lifecycle does not know (`column` names it), or one the driver cannot read into the column's
/// type at all (an `int` past `i32::MAX` in `SQLite`, a time it cannot parse, `PostgreSQL`'s
/// `infinity`; `column` is `None`). A claim, a purge or the executor that locks it quarantines it
/// ([`super::quarantine`]); a listing reports it beside the tasks; a read of it alone fails with
/// [`TaskStoreError::CorruptRow`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UndecodableTask {
    /// The task.
    pub(crate) id: i64,
    /// The column, when the lifecycle refused its value.
    pub(crate) column: Option<&'static str>,
}

impl UndecodableTask {
    /// The task `id`, whose row the driver could not read ([`aster_forge_db::is_row_decode_failure`]).
    pub(crate) const fn unreadable(id: i64) -> Self {
        Self { id, column: None }
    }
}

impl From<UndecodableTask> for TaskStoreError {
    fn from(task: UndecodableTask) -> Self {
        Self::CorruptRow {
            id: task.id,
            column: task.column,
        }
    }
}

/// The rows the store can read and [`StoredTask::decode`] accepts, as far as SQL can tell, on
/// `backend`: a status some Forge version writes and a retry decision `manual`, `never` or none
/// (both columns are binary keys, compared byte for byte on every backend, so `'Pending'` and
/// `'pending '` are no status, and the comparison uses the indexes as stored); an attempt count
/// in `0..=i32::MAX`; a finished task with a finish time; and times the driver can read where SQL
/// tells (`PostgreSQL`: finite; `SQLite`: text `julianday` parses).
///
/// Claims, purges and the purge's count of undecodable tasks filter with it, so a known-bad row
/// written outside the store never reaches them. It is only that: correctness does not depend on
/// it. Values it cannot tell slip past (`SQLite` text `'2024-01-01'` or `'now'`, which `julianday`
/// parses and the driver does not; a `BLOB` or non-UTF-8 text; a `REAL` in an integer column;
/// `MySQL` zero dates written under a non-strict `sql_mode`; `PostgreSQL` years past `chrono`'s
/// range): every row a claim or purge locks is decoded again, and one that does not decode is
/// quarantined ([`super::walk::Candidates`], [`super::quarantine`]). A test keeps the condition
/// in step with the decoding for the cases it covers.
pub(crate) fn decodable(backend: DatabaseBackend) -> Condition {
    let failed = status_str(TaskLifecycleState::Failed);
    let terminal = [
        TaskLifecycleState::Succeeded,
        TaskLifecycleState::Failed,
        TaskLifecycleState::Canceled,
    ]
    .map(status_str);
    let mut condition = Condition::all()
        .add(column(Column::Status).is_in(TaskLifecycleState::ALL.map(status_str)))
        .add(column(Column::AttemptCount).gte(0))
        .add(column(Column::AttemptCount).lte(i32::MAX))
        .add(
            Condition::any()
                .add(column(Column::Status).ne(failed))
                .add(column(Column::FailureRetry).is_null())
                .add(column(Column::FailureRetry).is_in([
                    TaskFailureRetry::Manual.as_str(),
                    TaskFailureRetry::Never.as_str(),
                ])),
        )
        .add(
            Condition::any()
                .add(column(Column::Status).is_not_in(terminal))
                .add(column(Column::FinishedAt).is_not_null()),
        );
    for time in [Column::NextRunAt, Column::CreatedAt, Column::UpdatedAt] {
        if let Some(readable) = readable_time(backend, time) {
            condition = condition.add(readable);
        }
    }
    for time in [
        Column::LeaseExpiresAt,
        Column::LastHeartbeatAt,
        Column::ProcessingStartedAt,
        Column::StartedAt,
        Column::FinishedAt,
    ] {
        if let Some(readable) = readable_time(backend, time) {
            condition = condition.add(Condition::any().add(column(time).is_null()).add(readable));
        }
    }
    condition
}

/// `column` of the task table.
fn column(column: Column) -> Expr {
    Expr::col((Entity, column))
}

/// A condition true when the time in `column` is one the driver reads on `backend`, as far as SQL
/// tells: finite on `PostgreSQL`, a time `SQLite`'s `julianday` parses (it parses some the driver
/// does not). `None` on `MySQL`: its `datetime(6)` holds a zero date only when written under a
/// non-strict `sql_mode`, which the quarantine catches when a claim or purge reads the row.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "`DatabaseBackend` is `#[non_exhaustive]`: the backends not named need no check"
)]
fn readable_time(backend: DatabaseBackend, time: Column) -> Option<SimpleExpr> {
    match backend {
        DatabaseBackend::Postgres => {
            Some(Func::cust(Alias::new("isfinite")).arg(column(time)).into())
        }
        DatabaseBackend::Sqlite => {
            Some(Expr::expr(Func::cust(Alias::new("julianday")).arg(column(time))).is_not_null())
        }
        _ => None,
    }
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
