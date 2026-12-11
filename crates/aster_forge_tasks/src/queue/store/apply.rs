//! The executor: every lifecycle event a task receives, applied under its row lock.
//!
//! A claim is not among the [`TaskChange`]s: only [`TaskStore::claim`] builds a
//! [`TaskEvent::Claim`], under the lane's lock and within its quota, and writes it through
//! [`write_transition`]. Nothing that applies a change by id can claim a task.

#![cfg_attr(
    not(all(test, feature = "migrations")),
    expect(
        dead_code,
        reason = "the queue handle (#695 PR 2) is the store's caller; until then only the tests are"
    )
)]

use std::num::NonZeroU32;
use std::time::Duration;

use aster_forge_db::clock::WaitBound;
use aster_forge_db::is_row_decode_failure;
use aster_forge_db::lock::{LockedOne, LockingSelect as _};
use aster_forge_db::retry::RetryConfig;
use aster_forge_db::transaction::{Attempt, InTransaction, with_transaction_retrying};
use aster_forge_db::{DatabaseErrorKind, DbError};
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::text::FreeText;
use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Expr, SimpleExpr};
use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _};

use super::entity::task::{
    Column, DISPLAY_NAME_WIDTH, ERROR_CODE_WIDTH, Entity, LAST_ERROR_MAX_BYTES, Model,
    STATUS_TEXT_WIDTH,
};
use super::quarantine::quarantine;
use super::row::{StoredTask, UndecodableTask, state_columns, written};
use super::{Result, TaskField, TaskStore, TaskStoreError, check_json, database, operator_text};
use crate::{ProcessingToken, TaskEffects, TaskEvent, TaskRefusal, TaskRetryClass, TaskTransition};

/// What a worker's progress writes besides renewing its lease, and what a success writes as the
/// task's final progress.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ProgressWrite {
    /// Progress done.
    pub(crate) current: i64,
    /// Progress total.
    pub(crate) total: i64,
    /// The short progress text (cut to the column), or none.
    pub(crate) text: Option<String>,
    /// The steps, when they changed.
    pub(crate) steps_json: Option<String>,
    /// The handler's saved state, when it changed.
    pub(crate) state_json: Option<String>,
    /// A new operator-facing name, when the task renamed itself.
    pub(crate) display_name: Option<String>,
}

/// What a failure records: a stable code and operator text, each cut to its column, and the
/// steps with the active one marked failed (written in the same statement as the failure).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FailureWrite<'a> {
    /// The stable code.
    pub(crate) code: &'a str,
    /// The operator text.
    pub(crate) message: &'a str,
    /// The final steps, when the kind has steps.
    pub(crate) steps_json: Option<&'a str>,
}

/// One lifecycle event a task receives by id, and the columns it writes besides the lifecycle
/// state. There is no claim and no purge: a claim is the lane's ([`TaskStore::claim`]), a purge
/// is retention's (`TaskStore::purge_finished`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TaskChange<'a> {
    /// The worker's heartbeat.
    Heartbeat {
        /// The worker's claim.
        token: ProcessingToken,
        /// The renewed lease.
        lease_ttl: crate::LeaseTtl,
    },
    /// The worker's progress.
    Progress {
        /// The worker's claim.
        token: ProcessingToken,
        /// The renewed lease.
        lease_ttl: crate::LeaseTtl,
        /// What it records.
        progress: &'a ProgressWrite,
    },
    /// The handler returned its output; `progress` is the task's final progress, written with
    /// the success.
    Succeed {
        /// The worker's claim.
        token: ProcessingToken,
        /// The output.
        output_json: &'a str,
        /// The final progress, steps and saved state.
        progress: &'a ProgressWrite,
    },
    /// The handler failed.
    Fail {
        /// The worker's claim.
        token: ProcessingToken,
        /// How the failure may be retried.
        class: TaskRetryClass,
        /// The kind's attempt budget.
        max_attempts: NonZeroU32,
        /// The delay before an automatic retry.
        retry_delay: Duration,
        /// What it records.
        failure: FailureWrite<'a>,
    },
    /// The worker gives the task back without an outcome.
    Release {
        /// The worker's claim.
        token: ProcessingToken,
    },
    /// The worker acknowledges a requested cancellation.
    AcknowledgeCancel {
        /// The worker's claim.
        token: ProcessingToken,
    },
    /// The product asks to cancel the task.
    RequestCancel,
    /// An operator queues a failed task again: the run starts over, with the kind's initial
    /// steps when it has steps.
    ManualRetry {
        /// The kind's initial steps.
        steps_json: Option<&'a str>,
    },
}

impl TaskChange<'_> {
    /// The lifecycle event.
    pub(crate) const fn event(&self) -> TaskEvent {
        match *self {
            Self::Heartbeat { token, lease_ttl } => TaskEvent::Heartbeat { token, lease_ttl },
            Self::Progress {
                token, lease_ttl, ..
            } => TaskEvent::Progress { token, lease_ttl },
            Self::Succeed { token, .. } => TaskEvent::Succeed { token },
            Self::Fail {
                token,
                class,
                max_attempts,
                retry_delay,
                ..
            } => TaskEvent::Fail {
                token,
                class,
                max_attempts,
                retry_delay,
            },
            Self::Release { token } => TaskEvent::Release { token },
            Self::AcknowledgeCancel { token } => TaskEvent::AcknowledgeCancel { token },
            Self::RequestCancel => TaskEvent::RequestCancel,
            Self::ManualRetry { .. } => TaskEvent::ManualRetry,
        }
    }

    /// Refuses JSON larger than a task stores: [`TaskStore::apply`] calls it before it begins its
    /// transaction, [`TaskStore::apply_in`] before its first statement in the caller's.
    fn validate(&self) -> Result<()> {
        let progress = |progress: &ProgressWrite| {
            check_json(TaskField::Steps, progress.steps_json.as_deref())?;
            check_json(TaskField::State, progress.state_json.as_deref())
        };
        match self {
            Self::Progress { progress: p, .. } => progress(p),
            Self::Succeed {
                output_json,
                progress: p,
                ..
            } => {
                check_json(TaskField::Output, Some(output_json))?;
                progress(p)
            }
            Self::Fail { failure, .. } => check_json(TaskField::Steps, failure.steps_json),
            Self::ManualRetry { steps_json } => check_json(TaskField::Steps, *steps_json),
            Self::Heartbeat { .. }
            | Self::Release { .. }
            | Self::AcknowledgeCancel { .. }
            | Self::RequestCancel => Ok(()),
        }
    }

    /// The columns this change writes besides the lifecycle state, set on `row` too.
    fn columns(&self, row: &mut Model, now: DateTime<Utc>) -> Vec<(Column, SimpleExpr)> {
        let mut columns = Columns {
            row,
            set: Vec::new(),
        };
        match self {
            Self::Heartbeat { .. } => columns.heartbeat(now),
            Self::Progress { progress, .. } => {
                columns.heartbeat(now);
                columns.progress(progress);
            }
            Self::Succeed {
                output_json,
                progress,
                ..
            } => {
                columns.run_ended();
                columns.progress(progress);
                columns.result(Some(output_json));
                columns.error(None, None);
            }
            Self::Fail { failure, .. } => {
                columns.run_ended();
                columns.status_text(None);
                columns.error(
                    Some(operator_text(failure.code, ERROR_CODE_WIDTH)),
                    Some(FreeText::bytes(failure.message, LAST_ERROR_MAX_BYTES).into_string()),
                );
                if let Some(steps) = failure.steps_json {
                    columns.steps(steps);
                }
            }
            Self::Release { .. } | Self::AcknowledgeCancel { .. } => {
                columns.run_ended();
                columns.status_text(None);
            }
            // An operator's retry starts the run over: no progress, start, result or failure
            // stands any more.
            Self::ManualRetry { steps_json } => {
                columns.run_ended();
                columns.status_text(None);
                columns.result(None);
                columns.error(None, None);
                columns.row.progress_current = 0;
                columns
                    .set
                    .push((Column::ProgressCurrent, Expr::value(0_i64)));
                columns.row.started_at = None;
                columns.set.push((Column::StartedAt, none_time()));
                if let Some(steps) = steps_json {
                    columns.steps(steps);
                }
            }
            Self::RequestCancel => {}
        }
        columns.set
    }
}

/// The columns a change writes, kept in step with the in-memory row it returns.
struct Columns<'r> {
    row: &'r mut Model,
    set: Vec<(Column, SimpleExpr)>,
}

impl Columns<'_> {
    fn heartbeat(&mut self, now: DateTime<Utc>) {
        self.row.last_heartbeat_at = Some(now);
        self.set
            .push((Column::LastHeartbeatAt, Expr::value(Some(now))));
    }

    /// The run's lease ended: no claim time or heartbeat stands (`claimed_by` stays, for
    /// operators).
    fn run_ended(&mut self) {
        self.row.processing_started_at = None;
        self.row.last_heartbeat_at = None;
        self.set.push((Column::ProcessingStartedAt, none_time()));
        self.set.push((Column::LastHeartbeatAt, none_time()));
    }

    fn status_text(&mut self, text: Option<String>) {
        self.set
            .push((Column::StatusText, Expr::value(text.clone())));
        self.row.status_text = text;
    }

    fn steps(&mut self, steps: &str) {
        self.row.steps_json = Some(steps.to_owned());
        self.set.push((Column::StepsJson, Expr::value(Some(steps))));
    }

    fn result(&mut self, output: Option<&str>) {
        self.row.result_json = output.map(str::to_owned);
        self.set.push((Column::ResultJson, Expr::value(output)));
    }

    fn error(&mut self, code: Option<String>, message: Option<String>) {
        self.set
            .push((Column::ErrorCode, Expr::value(code.clone())));
        self.set
            .push((Column::LastError, Expr::value(message.clone())));
        self.row.error_code = code;
        self.row.last_error = message;
    }

    fn progress(&mut self, progress: &ProgressWrite) {
        self.row.progress_current = progress.current;
        self.row.progress_total = progress.total;
        self.set
            .push((Column::ProgressCurrent, Expr::value(progress.current)));
        self.set
            .push((Column::ProgressTotal, Expr::value(progress.total)));
        self.status_text(
            progress
                .text
                .as_deref()
                .map(|text| operator_text(text, STATUS_TEXT_WIDTH)),
        );
        if let Some(steps) = &progress.steps_json {
            self.steps(steps);
        }
        if let Some(state) = &progress.state_json {
            self.row.state_json = Some(state.clone());
            self.set
                .push((Column::StateJson, Expr::value(Some(state.as_str()))));
        }
        if let Some(name) = &progress.display_name {
            let name = operator_text(name, DISPLAY_NAME_WIDTH);
            self.set
                .push((Column::DisplayName, Expr::value(name.as_str())));
            self.row.display_name = name;
        }
    }
}

fn none_time() -> SimpleExpr {
    Expr::value(Option::<DateTime<Utc>>::None)
}

/// What applying a change did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Applied {
    /// The new state was written: `task` as it now stands, and what the caller does after its
    /// commit.
    Written {
        /// The task as written.
        task: StoredTask,
        /// The after-commit effects.
        effects: TaskEffects,
    },
    /// Retention deleted the task.
    Purged,
    /// Nothing changed, for `refusal`; `task` is the row as it stands.
    Refused {
        /// The task as read under its lock.
        task: StoredTask,
        /// Why nothing changed.
        refusal: TaskRefusal,
    },
    /// No task of the namespace has this id.
    Missing,
}

/// What the fence of a product transaction found ([`TaskStore::fence_in`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskFence {
    /// The worker holds the task: its token, `Processing`, and a lease that has not ended. The
    /// row stays locked until the product's transaction ends.
    Held,
    /// The worker no longer holds the task, for this reason (as [`TaskState::next`] refuses a
    /// worker event).
    ///
    /// [`TaskState::next`]: crate::TaskState::next
    Refused(TaskRefusal),
    /// The worker's lease ended: another consumer may reclaim the task once the product's
    /// transaction ends, so its writes must not commit.
    LeaseEnded,
}

impl TaskStore {
    /// Applies `change` to the task `id` of `namespace` in `txn`: locks its row, reads the clock
    /// after the lock (D1), decides with [`TaskState::next`](crate::TaskState::next), and
    /// writes the result in one `UPDATE` by id (one `DELETE` for a purge), never reading the row
    /// back (#211). The caller commits `txn`, then carries out the effects.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::InvalidEntry`] for JSON larger than a task stores (before any
    /// statement), [`TaskStoreError::Clock`], [`TaskStoreError::CorruptRow`] for a row that does
    /// not decode (also one the driver cannot read: it is quarantined in `txn`, which persists
    /// only if the caller commits; otherwise the next claim or purge that meets it quarantines
    /// it), and [`TaskStoreError::Database`] for a failed statement.
    pub(crate) async fn apply_in(
        &self,
        txn: &impl InTransaction,
        namespace: &ReverseDns,
        id: i64,
        change: &TaskChange<'_>,
    ) -> Result<Applied> {
        change.validate()?;
        self.apply_locked(txn, namespace, id, change)
            .await?
            .map_err(TaskStoreError::from)
    }

    /// [`Self::apply_in`]'s work, with a row that does not decode quarantined in `txn` and
    /// returned as `Err`, so a caller owning `txn` can commit the quarantine.
    async fn apply_locked(
        &self,
        txn: &impl InTransaction,
        namespace: &ReverseDns,
        id: i64,
        change: &TaskChange<'_>,
    ) -> Result<std::result::Result<Applied, UndecodableTask>> {
        let Some(locked) = self.lock_task(txn, namespace, id).await? else {
            return Ok(Ok(Applied::Missing));
        };
        let (task, now) = match locked {
            Ok(locked) => locked,
            Err(undecodable) => return Ok(Err(undecodable)),
        };
        aster_forge_db::pause_point!("tasks_apply.locked");
        write_transition(txn, task, &change.event(), now, |row| {
            change.columns(row, now)
        })
        .await
        .map(Ok)
    }

    /// Locks the task `id` of `namespace` in `txn` and decodes it, with the clock read after the
    /// lock (D1). `None` when there is no such task; `Some(Err)` for a row that does not decode,
    /// which is quarantined in `txn` (by id alone; a row the driver could not read at all is
    /// dated with a reading taken without the lock's witness, a diagnostic time).
    async fn lock_task(
        &self,
        txn: &impl InTransaction,
        namespace: &ReverseDns,
        id: i64,
    ) -> Result<Option<std::result::Result<(StoredTask, DateTime<Utc>), UndecodableTask>>> {
        let locked = Entity::find_by_id(id)
            .filter(Column::Namespace.eq(namespace.as_str()))
            .one_for_update(txn)
            .await;
        let (undecodable, now) = match locked {
            Ok(LockedOne::Absent) => return Ok(None),
            Ok(LockedOne::Found(locked)) => {
                let now = self.clock.now(&locked).map_err(TaskStoreError::Clock)?;
                match StoredTask::decode(locked.into_row()) {
                    Ok(task) => return Ok(Some(Ok((task, now)))),
                    Err(undecodable) => (undecodable, now),
                }
            }
            Err(error) if is_row_decode_failure(&error) => {
                let now = self
                    .clock
                    .now_unlocked(WaitBound::NoLock)
                    .map_err(TaskStoreError::Clock)?;
                (UndecodableTask::unreadable(id), now)
            }
            Err(error) => return Err(database(error)),
        };
        quarantine(txn, id, now).await?;
        Ok(Some(Err(undecodable)))
    }

    /// [`Self::apply_in`] in a transaction of its own, run again after a deadlock or a
    /// serialization failure.
    ///
    /// # Errors
    ///
    /// As [`Self::apply_in`].
    pub(crate) async fn apply(
        &self,
        namespace: &ReverseDns,
        id: i64,
        change: &TaskChange<'_>,
    ) -> Result<Applied> {
        // Before `BEGIN`: a refused change takes no lock (on `SQLite`, not the writer lock).
        change.validate()?;
        // A row that does not decode is quarantined and the quarantine committed, then refused.
        with_transaction_retrying(
            &self.db,
            &RetryConfig::deadlock(),
            |Attempt { txn, .. }| Box::pin(self.apply_locked(txn, namespace, id, change)),
            TaskStoreError::is_retryable,
        )
        .await?
        .map_err(TaskStoreError::from)
    }

    /// Whether the worker with `token` still holds the task `id`, checked in the product's
    /// transaction `txn` under the task's row lock: its token, `Processing`, and a lease that
    /// has not ended at the clock read after the lock. The lock keeps every other claim,
    /// outcome and cancellation out until `txn` ends, so the product's writes in `txn` commit
    /// only while the worker holds the task.
    ///
    /// # Errors
    ///
    /// As [`Self::apply_in`] (a row that does not decode is quarantined in `txn`).
    pub(crate) async fn fence_in(
        &self,
        txn: &impl InTransaction,
        namespace: &ReverseDns,
        id: i64,
        token: ProcessingToken,
    ) -> Result<TaskFence> {
        let Some(locked) = self.lock_task(txn, namespace, id).await? else {
            return Ok(TaskFence::Refused(TaskRefusal::Stale));
        };
        let (task, now) = locked?;
        aster_forge_db::pause_point!("tasks_fence.locked");
        let state = task.state;
        if let Err(refusal) = state.held(token) {
            return Ok(TaskFence::Refused(refusal));
        }
        // `held` passed, so the task is `Processing`: only its lease is left to check.
        Ok(match state.phase.lease_expires_at() {
            Some(lease_expires_at) if lease_expires_at > now => TaskFence::Held,
            Some(_) | None => TaskFence::LeaseEnded,
        })
    }
}

/// Writes what `event` does to `task`, whose row `txn` holds locked, at `now`: the lifecycle
/// columns of the new state and `columns(row)` (the columns the change writes besides them, set
/// on the returned row too), in one `UPDATE` by id; a purge is one `DELETE`. A refusal writes
/// nothing.
pub(super) async fn write_transition(
    txn: &impl InTransaction,
    mut task: StoredTask,
    event: &TaskEvent,
    now: DateTime<Utc>,
    columns: impl FnOnce(&mut Model) -> Vec<(Column, SimpleExpr)>,
) -> Result<Applied> {
    let id = task.row.id;
    match task.state.next(event, now) {
        TaskTransition::Refused(refusal) => Ok(Applied::Refused { task, refusal }),
        TaskTransition::Purged => {
            #[expect(
                clippy::disallowed_methods,
                reason = "one task row by its primary key, which the executor's read locked"
            )]
            let deleted = Entity::delete_many()
                .filter(Column::Id.eq(id))
                .exec(txn)
                .await
                .map_err(database)?;
            one_row(deleted.rows_affected)?;
            Ok(Applied::Purged)
        }
        TaskTransition::Applied { state, effects } => {
            let mut set = state_columns(&state, now);
            set.extend(columns(&mut task.row));
            #[expect(
                clippy::disallowed_methods,
                reason = "one task row by its primary key, which the executor's read locked"
            )]
            let mut update = Entity::update_many();
            for (column, value) in set {
                update = update.col_expr(column, value);
            }
            let updated = update
                .filter(Column::Id.eq(id))
                .exec(txn)
                .await
                .map_err(database)?;
            one_row(updated.rows_affected)?;
            Ok(Applied::Written {
                task: StoredTask {
                    row: written(task.row, &state, now),
                    state,
                },
                effects,
            })
        }
    }
}

/// A statement by the primary key of a row this transaction holds locked touched exactly it.
fn one_row(rows_affected: u64) -> Result<()> {
    if rows_affected == 1 {
        Ok(())
    } else {
        Err(TaskStoreError::Database(DbError::Inferred {
            kind: DatabaseErrorKind::SerializationFailure,
            what: "a locked task row was not written by its primary key",
        }))
    }
}
