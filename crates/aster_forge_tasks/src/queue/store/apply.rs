//! The executor: every lifecycle event a task receives, applied under its row lock.

#![cfg_attr(
    not(all(test, feature = "migrations")),
    expect(
        dead_code,
        reason = "the queue handle (#695 PR 2) is the store's caller; until then only the tests are"
    )
)]

use std::num::NonZeroU32;
use std::time::Duration;

use aster_forge_db::lock::{LockedOne, LockingSelect as _};
use aster_forge_db::retry::RetryConfig;
use aster_forge_db::transaction::{Attempt, InTransaction, with_transaction_retrying};
use aster_forge_db::{DatabaseErrorKind, DbError};
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::reverse_dns::ReverseDns;
use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Expr, SimpleExpr};
use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _};

use super::entity::task::{
    Column, DISPLAY_NAME_WIDTH, ERROR_CODE_WIDTH, Entity, Model, STATUS_TEXT_WIDTH,
};
use super::row::{StoredTask, state_columns, written};
use super::{Result, TaskStore, TaskStoreError, bounded, database};
use crate::{
    LeaseTtl, ProcessingToken, TaskEffects, TaskEvent, TaskRefusal, TaskRetryClass,
    TaskTransition,
};

/// What a worker's progress writes besides renewing its lease.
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

/// What a failure records: a stable code and operator text, both cut to their columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FailureWrite<'a> {
    /// The stable code.
    pub(crate) code: &'a str,
    /// The operator text.
    pub(crate) message: &'a str,
}

/// One lifecycle event and the columns it writes besides the lifecycle state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TaskChange<'a> {
    /// A consumer's claim (only through [`TaskStore::claim`], under the lane's lock).
    Claim {
        /// The lease.
        lease_ttl: LeaseTtl,
    },
    /// The worker's heartbeat.
    Heartbeat {
        /// The worker's claim.
        token: ProcessingToken,
        /// The renewed lease.
        lease_ttl: LeaseTtl,
    },
    /// The worker's progress.
    Progress {
        /// The worker's claim.
        token: ProcessingToken,
        /// The renewed lease.
        lease_ttl: LeaseTtl,
        /// What it records.
        progress: &'a ProgressWrite,
    },
    /// The handler returned its output.
    Succeed {
        /// The worker's claim.
        token: ProcessingToken,
        /// The output.
        output_json: &'a str,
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
    /// An operator queues a failed task again.
    ManualRetry,
    /// Retention removes a task that finished before the boundary.
    Purge {
        /// The retention boundary.
        finished_before: DateTime<Utc>,
    },
}

impl TaskChange<'_> {
    /// The lifecycle event.
    pub(crate) const fn event(&self) -> TaskEvent {
        match *self {
            Self::Claim { lease_ttl } => TaskEvent::Claim { lease_ttl },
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
            Self::ManualRetry => TaskEvent::ManualRetry,
            Self::Purge { finished_before } => TaskEvent::Purge { finished_before },
        }
    }

    /// The columns this change writes besides the lifecycle state, set on `row` too.
    fn extra(
        &self,
        row: &mut Model,
        now: DateTime<Utc>,
        instance: &RuntimeId,
    ) -> Vec<(Column, SimpleExpr)> {
        let mut columns = Vec::new();
        match self {
            Self::Claim { .. } => {
                let started_at = row.started_at.unwrap_or(now);
                row.claimed_by = Some(instance.as_str().to_owned());
                row.processing_started_at = Some(now);
                row.last_heartbeat_at = Some(now);
                row.started_at = Some(started_at);
                columns.push((Column::ClaimedBy, Expr::value(instance.as_str())));
                columns.push((Column::ProcessingStartedAt, Expr::value(Some(now))));
                columns.push((Column::LastHeartbeatAt, Expr::value(Some(now))));
                columns.push((Column::StartedAt, Expr::value(Some(started_at))));
            }
            Self::Heartbeat { .. } => {
                row.last_heartbeat_at = Some(now);
                columns.push((Column::LastHeartbeatAt, Expr::value(Some(now))));
            }
            Self::Progress { progress, .. } => {
                let text = progress
                    .text
                    .as_deref()
                    .map(|text| bounded(text, STATUS_TEXT_WIDTH));
                row.last_heartbeat_at = Some(now);
                row.progress_current = progress.current;
                row.progress_total = progress.total;
                row.status_text.clone_from(&text);
                columns.push((Column::LastHeartbeatAt, Expr::value(Some(now))));
                columns.push((Column::ProgressCurrent, Expr::value(progress.current)));
                columns.push((Column::ProgressTotal, Expr::value(progress.total)));
                columns.push((Column::StatusText, Expr::value(text)));
                if let Some(steps) = &progress.steps_json {
                    row.steps_json = Some(steps.clone());
                    columns.push((Column::StepsJson, Expr::value(Some(steps.as_str()))));
                }
                if let Some(state) = &progress.state_json {
                    row.state_json = Some(state.clone());
                    columns.push((Column::StateJson, Expr::value(Some(state.as_str()))));
                }
                if let Some(name) = &progress.display_name {
                    let name = bounded(name, DISPLAY_NAME_WIDTH);
                    columns.push((Column::DisplayName, Expr::value(name.as_str())));
                    row.display_name = name;
                }
            }
            Self::Succeed { output_json, .. } => {
                row.result_json = Some((*output_json).to_owned());
                columns.push((Column::ResultJson, Expr::value(Some(*output_json))));
            }
            Self::Fail { failure, .. } => {
                let code = bounded(failure.code, ERROR_CODE_WIDTH);
                columns.push((Column::ErrorCode, Expr::value(Some(code.as_str()))));
                columns.push((Column::LastError, Expr::value(Some(failure.message))));
                row.error_code = Some(code);
                row.last_error = Some(failure.message.to_owned());
            }
            // An operator's retry starts the task over: no failure stands any more.
            Self::ManualRetry => {
                row.error_code = None;
                row.last_error = None;
                columns.push((Column::ErrorCode, Expr::value(Option::<String>::None)));
                columns.push((Column::LastError, Expr::value(Option::<String>::None)));
            }
            Self::Release { .. }
            | Self::AcknowledgeCancel { .. }
            | Self::RequestCancel
            | Self::Purge { .. } => {}
        }
        columns
    }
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

impl TaskStore {
    /// Applies `change` to the task `id` of `namespace` in `txn`: locks its row, reads the clock
    /// after the lock (D1), decides with [`TaskState::next`](crate::TaskState::next), and
    /// writes the result in one `UPDATE` by id (one `DELETE` for a purge), never reading the row
    /// back (#211). The caller commits `txn`, then carries out the effects.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Clock`], [`TaskStoreError::CorruptRow`] for a row that does not decode,
    /// and [`TaskStoreError::Database`] for a failed statement.
    pub(crate) async fn apply_in(
        &self,
        txn: &impl InTransaction,
        namespace: &ReverseDns,
        id: i64,
        change: &TaskChange<'_>,
    ) -> Result<Applied> {
        let LockedOne::Found(locked) = Entity::find_by_id(id)
            .filter(Column::Namespace.eq(namespace.as_str()))
            .one_for_update(txn)
            .await
            .map_err(database)?
        else {
            return Ok(Applied::Missing);
        };
        let now = self.clock.now(&locked).map_err(TaskStoreError::Clock)?;
        aster_forge_db::pause_point!("tasks_apply.locked");
        let task = StoredTask::decode(locked.into_row())?;
        transition(txn, task, change, now, &self.instance).await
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
        with_transaction_retrying(
            &self.db,
            &RetryConfig::deadlock(),
            |Attempt { txn, .. }| Box::pin(self.apply_in(txn, namespace, id, change)),
            TaskStoreError::is_retryable,
        )
        .await
    }

    /// Whether the worker with `token` still holds the task `id`, checked in the product's
    /// transaction `txn` under the task's row lock: the lock keeps every other claim, outcome
    /// and cancellation out until `txn` ends, so the product's writes in `txn` commit only while
    /// the worker holds the task.
    ///
    /// # Errors
    ///
    /// As [`Self::apply_in`].
    pub(crate) async fn fence_in(
        &self,
        txn: &impl InTransaction,
        namespace: &ReverseDns,
        id: i64,
        token: ProcessingToken,
    ) -> Result<std::result::Result<(), TaskRefusal>> {
        let LockedOne::Found(locked) = Entity::find_by_id(id)
            .filter(Column::Namespace.eq(namespace.as_str()))
            .one_for_update(txn)
            .await
            .map_err(database)?
        else {
            return Ok(Err(TaskRefusal::Stale));
        };
        Ok(StoredTask::decode(locked.into_row())?.state.held(token))
    }
}

/// Writes what `change` does to `task`, whose row `txn` holds locked, at `now`.
pub(super) async fn transition(
    txn: &impl InTransaction,
    mut task: StoredTask,
    change: &TaskChange<'_>,
    now: DateTime<Utc>,
    instance: &RuntimeId,
) -> Result<Applied> {
    let id = task.row.id;
    match task.state.next(&change.event(), now) {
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
            let mut columns = state_columns(&state, now);
            columns.extend(change.extra(&mut task.row, now, instance));
            #[expect(
                clippy::disallowed_methods,
                reason = "one task row by its primary key, which the executor's read locked"
            )]
            let mut update = Entity::update_many();
            for (column, value) in columns {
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
