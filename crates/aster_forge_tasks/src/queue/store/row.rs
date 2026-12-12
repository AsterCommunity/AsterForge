//! A stored task row and its lifecycle state: the one decoding of the status, token, lease and
//! failure columns into a [`TaskState`], and the one encoding of a [`TaskState`] into them.

use aster_forge_db::is_row_decode_failure;
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::sea_query::{Expr, SimpleExpr};
use sea_orm::{
    ColumnTrait as _, DbErr, DeleteMany, EntityTrait as _, FromQueryResult, QueryFilter as _,
    QueryResult, UpdateMany,
};

use super::TaskStoreError;
use super::entity::task::{Column, Entity, Model};
use super::quarantine::Quarantine;
use crate::queue::lease::MAX_LEASE_SECS;
use crate::{ProcessingToken, TaskFailureRetry, TaskPhase, TaskSetAside, TaskState, TaskStatus};

/// The `UPDATE` of the one task row `id`, by its full primary key, to which a caller adds its
/// columns. #543's one-row exemption: every caller runs it in its transaction on the row its own
/// read locked first (the change's `one_for_update`, the walk's locking read, the reconcile's
/// `one_for_update_skip_locked`), so it locks no other row.
pub(super) fn update_locked(id: i64) -> UpdateMany<Entity> {
    #[expect(
        clippy::disallowed_methods,
        reason = "#543 one-row exemption: one task row by its full primary key, under the row lock the caller's locking read took"
    )]
    let update = Entity::update_many();
    update.filter(Column::Id.eq(id))
}

/// The `DELETE` of the one task row `id`, by its full primary key. #543's one-row exemption, as
/// [`update_locked`]: the change that purges it holds the row's lock.
pub(super) fn delete_locked(id: i64) -> DeleteMany<Entity> {
    #[expect(
        clippy::disallowed_methods,
        reason = "#543 one-row exemption: one task row by its full primary key, under the row lock the change's locking read took"
    )]
    let delete = Entity::delete_many();
    delete.filter(Column::Id.eq(id))
}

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
    /// The [`UndecodableTask`] of a value no Forge version writes: a status it does not know, an
    /// attempt count outside `0..=i32::MAX`, an unknown retry decision, a finished row without a
    /// finish time (the import fills it), a queued or held row whose token is `i64::MAX` (no claim
    /// could follow; 2^63 claims of one task do not happen), or a lease ending more than the
    /// longest lease (a day) after the row was last written (a lease in the far future would
    /// hold a cluster slot for good).
    pub(crate) fn decode(row: Model) -> std::result::Result<Self, UndecodableTask> {
        let corrupt = |column: &'static str| UndecodableTask {
            id: row.id,
            column: Some(column),
        };
        let lease = match row.lease_expires_at {
            Some(lease) if lease > latest_lease(row.updated_at) => {
                return Err(corrupt("lease_expires_at"));
            }
            Some(lease) => lease,
            None => DateTime::UNIX_EPOCH,
        };
        let finished = || row.finished_at.ok_or_else(|| corrupt("finished_at"));
        let phase = match parse_status(&row.status).ok_or_else(|| corrupt("status"))? {
            TaskStatus::Pending => TaskPhase::Pending {
                due: row.next_run_at,
            },
            TaskStatus::Retry => TaskPhase::Retry {
                due: row.next_run_at,
            },
            TaskStatus::Processing => TaskPhase::Processing {
                lease_expires_at: lease,
            },
            TaskStatus::Canceling => TaskPhase::Canceling {
                lease_expires_at: lease,
            },
            TaskStatus::Succeeded => TaskPhase::Succeeded {
                finished_at: finished()?,
            },
            TaskStatus::Failed => TaskPhase::Failed {
                finished_at: finished()?,
                retry: match row.failure_retry.as_deref() {
                    Some("manual") => TaskFailureRetry::Manual,
                    Some("never") | None => TaskFailureRetry::Never,
                    Some(_) => return Err(corrupt("failure_retry")),
                },
            },
            TaskStatus::Canceled => TaskPhase::Canceled {
                finished_at: finished()?,
            },
        };
        let attempts =
            u32::try_from(row.attempt_count).map_err(|_negative| corrupt("attempt_count"))?;
        if row.processing_token == i64::MAX && phase.finished_at().is_none() {
            return Err(corrupt("processing_token"));
        }
        let set_aside = match row.quarantined_for.as_deref() {
            Some(reason) if reason == Quarantine::Finish.as_str() => TaskSetAside::ForFinish,
            Some(reason) if reason == Quarantine::Unreadable.as_str() => TaskSetAside::No,
            None => TaskSetAside::No,
            Some(_) => return Err(corrupt("quarantined_for")),
        };
        let state = TaskState {
            phase,
            token: ProcessingToken::new(row.processing_token),
            attempts,
            set_aside,
        };
        Ok(Self { row, state })
    }
}

/// A task holding a value no Forge version writes (written outside the store): a value its
/// lifecycle does not know (`column` names it), or one the driver cannot read into the column's
/// type at all (an `int` past `i32::MAX` in `SQLite`, a time it cannot parse, `PostgreSQL`'s
/// `infinity`; `column` is `None`). A claim or purge that locks it quarantines it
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

/// A row as read, or the task whose row the driver could not read (a value out of its type's
/// range or format, [`is_row_decode_failure`]): one statement reads a page and a bad row is no
/// error for the rest.
pub(super) struct ReadRow(std::result::Result<Model, UndecodableTask>);

impl ReadRow {
    pub(super) fn id(&self) -> i64 {
        match &self.0 {
            Ok(model) => model.id,
            Err(task) => task.id,
        }
    }

    pub(super) fn decode(self) -> std::result::Result<StoredTask, UndecodableTask> {
        self.0.and_then(StoredTask::decode)
    }
}

impl FromQueryResult for ReadRow {
    fn from_query_result(row: &QueryResult, pre: &str) -> std::result::Result<Self, DbErr> {
        match Model::from_query_result(row, pre) {
            Ok(model) => Ok(Self(Ok(model))),
            Err(error) if is_row_decode_failure(&error) => {
                let id: i64 = row.try_get(pre, "id")?;
                Ok(Self(Err(UndecodableTask::unreadable(id))))
            }
            Err(error) => Err(error),
        }
    }
}

/// The latest lease a row last written at `written` can hold: a claim or heartbeat writes the
/// lease and `updated_at` together, and no [`crate::LeaseTtl`] is longer than a day. A lease past
/// it (a sentinel such as 2038 or 2099) was written outside the store.
pub(crate) fn latest_lease(written: DateTime<Utc>) -> DateTime<Utc> {
    written
        .checked_add_signed(TimeDelta::seconds(i64::from(MAX_LEASE_SECS)))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

/// The stored wire value of `status`: the values both products' tables already hold.
pub(crate) const fn status_str(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Pending => "pending",
        TaskStatus::Processing => "processing",
        TaskStatus::Canceling => "canceling",
        TaskStatus::Retry => "retry",
        TaskStatus::Succeeded => "succeeded",
        TaskStatus::Failed => "failed",
        TaskStatus::Canceled => "canceled",
    }
}

/// The status a stored wire value names.
fn parse_status(value: &str) -> Option<TaskStatus> {
    TaskStatus::ALL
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
