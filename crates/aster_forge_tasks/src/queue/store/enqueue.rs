//! Enqueueing: a new task in the caller's transaction, once per dedupe key, and the ensure of
//! one live task per target.

use aster_forge_db::is_row_decode_failure;
use aster_forge_db::lock::{LockingSelect as _, Shared, insert_locked};
use aster_forge_db::transaction::{InTransaction, with_transaction};
use aster_forge_db::{DatabaseErrorKind, DbError};
use aster_forge_utils::reverse_dns::ReverseDns;
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::{
    ColumnTrait as _, EntityTrait as _, QueryFilter as _, QueryOrder as _, QuerySelect as _,
};

use super::entity::task::{ActiveModel, Column, DISPLAY_NAME_WIDTH, Entity, KEY_WIDTH, Model};
use super::row::{ReadRow, StoredTask, UndecodableTask, status_str};
use super::{
    Result, TaskField, TaskFieldProblem, TaskStore, TaskStoreError, check_json, database,
    operator_text,
};
use crate::queue::ensure::TaskEnqueueOutcome;
use crate::queue::ensure::decide_ensured_task;
use crate::{EnsuredTask, TaskState, TaskStatus};

/// A task to queue, as the queue handle encodes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NewTaskRow<'a> {
    /// The kind's wire value (validated by its type).
    pub(crate) kind: &'a str,
    /// The operator-facing name, cut to its column.
    pub(crate) display_name: &'a str,
    /// The kind's payload.
    pub(crate) payload_json: String,
    /// The kind's initial steps, if it declares any.
    pub(crate) steps_json: Option<String>,
    /// At most one task of the namespace holds a key.
    pub(crate) dedupe_key: Option<&'a str>,
    /// What an ensured task works on.
    pub(crate) target: Option<&'a str>,
    /// The product's scope key.
    pub(crate) subject: Option<&'a str>,
}

/// The time a new row holds until its stamp sets it, in the same transaction.
const UNSTAMPED: DateTime<Utc> = DateTime::UNIX_EPOCH;

impl NewTaskRow<'_> {
    /// Refuses an empty name and a key that is empty or longer than its column, before the
    /// database is touched. Keys are compared, so they are never cut.
    fn validate(&self) -> Result<()> {
        if self.display_name.trim().is_empty() {
            return Err(invalid(TaskField::DisplayName, TaskFieldProblem::Empty));
        }
        check_json(TaskField::Payload, Some(&self.payload_json))?;
        check_json(TaskField::Steps, self.steps_json.as_deref())?;
        for (field, key) in [
            (TaskField::DedupeKey, self.dedupe_key),
            (TaskField::Target, self.target),
            (TaskField::Subject, self.subject),
        ] {
            let Some(key) = key else { continue };
            if key.trim().is_empty() {
                return Err(invalid(field, TaskFieldProblem::Empty));
            }
            let max_chars = usize::try_from(KEY_WIDTH).unwrap_or(usize::MAX);
            if key.chars().count() > max_chars {
                return Err(invalid(field, TaskFieldProblem::TooLong { max_chars }));
            }
        }
        Ok(())
    }

    /// The row as inserted: pending, never claimed, with placeholder times.
    fn into_model(self, namespace: &ReverseDns) -> Model {
        Model {
            id: 0,
            namespace: namespace.as_str().to_owned(),
            kind: self.kind.to_owned(),
            status: status_str(TaskStatus::Pending).to_owned(),
            display_name: operator_text(self.display_name, DISPLAY_NAME_WIDTH),
            target: self.target.map(str::to_owned),
            dedupe_key: self.dedupe_key.map(str::to_owned),
            subject: self.subject.map(str::to_owned),
            payload_json: self.payload_json,
            result_json: None,
            state_json: None,
            steps_json: self.steps_json,
            progress_current: 0,
            progress_total: 0,
            status_text: None,
            attempt_count: 0,
            next_run_at: UNSTAMPED,
            processing_token: TaskState::queued(UNSTAMPED).token.get(),
            lease_expires_at: None,
            last_heartbeat_at: None,
            processing_started_at: None,
            claimed_by: None,
            started_at: None,
            finished_at: None,
            error_code: None,
            last_error: None,
            failure_retry: None,
            created_at: UNSTAMPED,
            updated_at: UNSTAMPED,
            quarantined_at: None,
            quarantined_for: None,
        }
    }
}

const fn invalid(field: TaskField, problem: TaskFieldProblem) -> TaskStoreError {
    TaskStoreError::InvalidEntry { field, problem }
}

impl TaskStore {
    /// Queues `task` in `txn` (the product's transaction, so the task exists only if the
    /// product's writes commit), due at once, unless its dedupe key is taken.
    ///
    /// One `INSERT` that does nothing when the key is taken; for a row it wrote, the clock is
    /// read after the insert took the row's lock (D1) and one `UPDATE` sets the times
    /// ([`aster_forge_db::lock::Inserted::stamp`]). The returned task is built from the request,
    /// the reported id and the stamped time, never read back (#211). When the key is taken, the
    /// row holding it is returned as [`TaskEnqueueOutcome::Deduplicated`] (a locking read, so a
    /// transaction sees the latest committed row).
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::InvalidEntry`] before any write; [`TaskStoreError::AfterInsert`] when
    /// the row was inserted and its times were not set (roll `txn` back);
    /// [`TaskStoreError::Database`]. An insert that skipped the row with no dedupe key holding
    /// it (the id sequence lagging behind imported ids, which each attempt advances) is a
    /// retryable serialization failure.
    pub(crate) async fn enqueue_in(
        &self,
        txn: &impl InTransaction,
        namespace: &ReverseDns,
        task: NewTaskRow<'_>,
    ) -> Result<TaskEnqueueOutcome<StoredTask>> {
        task.validate()?;
        let dedupe_key = task.dedupe_key.map(str::to_owned);
        let mut model = task.into_model(namespace);
        let mut row: ActiveModel = model.clone().into();
        row.id = sea_orm::ActiveValue::NotSet;
        let Some(inserted) = insert_locked(txn, row).await.map_err(database)? else {
            return held_by(txn, namespace, dedupe_key.as_deref()).await;
        };
        aster_forge_db::pause_point!("tasks_enqueue.after_insert");
        model.id = *inserted.key();
        let [now, ..] = inserted
            .stamp(
                &self.clock,
                [
                    (Column::CreatedAt, TimeDelta::zero()),
                    (Column::UpdatedAt, TimeDelta::zero()),
                    (Column::NextRunAt, TimeDelta::zero()),
                ],
            )
            .await
            .map_err(TaskStoreError::AfterInsert)?;
        model.created_at = now;
        model.updated_at = now;
        model.next_run_at = now;
        Ok(TaskEnqueueOutcome::Inserted(StoredTask {
            row: model,
            state: TaskState::queued(now),
        }))
    }

    /// At most one live task per target: the latest task of `task.kind` for `task.target`
    /// decides, as [`TaskQueue::ensure`](crate::TaskQueue::ensure)'s contract says (active: that task;
    /// failed: that task, nothing queued; none, succeeded or canceled: a new task), in one
    /// transaction. Two first ensures racing can both queue (the contract's accepted redundant
    /// task); a dedupe key makes one of them `AlreadyActive`.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::InvalidEntry`] for a task without a target, and those of
    /// [`Self::enqueue_in`]. Accepted limit: a newest task for the target that does not decode
    /// (written outside the store) makes this call return [`TaskStoreError::CorruptRow`] naming
    /// it; it is not quarantined, so every ensure for that kind and target fails the same way
    /// until an operator repairs or deletes the row. Other targets and kinds are unaffected.
    pub(crate) async fn ensure(
        &self,
        namespace: &ReverseDns,
        task: NewTaskRow<'_>,
    ) -> Result<EnsuredTask<StoredTask>> {
        ensure_valid(&task)?;
        with_transaction(&self.db, async |txn| {
            self.ensure_in(txn, namespace, task.clone()).await
        })
        .await
    }

    /// [`Self::ensure`] in the caller's transaction `txn`: the latest task for the target is
    /// read and a new one enqueued in the same transaction, so a product's owner row commits or
    /// rolls back with it.
    pub(crate) async fn ensure_in(
        &self,
        txn: &impl InTransaction,
        namespace: &ReverseDns,
        task: NewTaskRow<'_>,
    ) -> Result<EnsuredTask<StoredTask>> {
        ensure_valid(&task)?;
        let Some(target) = task.target else {
            return Err(invalid(TaskField::Target, TaskFieldProblem::Empty));
        };
        let latest = latest(txn, namespace, task.kind, target).await?;
        decide_ensured_task(latest, async || {
            self.enqueue_in(txn, namespace, task.clone()).await
        })
        .await
    }
}

/// The target and fields an ensure needs, checked before any transaction is opened.
fn ensure_valid(task: &NewTaskRow<'_>) -> Result<()> {
    if task.target.is_none() {
        return Err(invalid(TaskField::Target, TaskFieldProblem::Empty));
    }
    task.validate()
}

/// The newest task of `kind` for `target`.
///
/// An undecodable row (driver-read or lifecycle) is reported as [`TaskStoreError::CorruptRow`]
/// and left unmarked: the quarantine is only set by claims and purges, and skipping a corrupt
/// newest row would decide the ensure on stale state.
async fn latest(
    txn: &impl InTransaction,
    namespace: &ReverseDns,
    kind: &str,
    target: &str,
) -> Result<Option<StoredTask>> {
    Entity::find()
        .filter(Column::Namespace.eq(namespace.as_str()))
        .filter(Column::Kind.eq(kind))
        .filter(Column::Target.eq(target))
        .order_by_desc(Column::Id)
        .into_model::<ReadRow>()
        .one(txn)
        .await
        .map_err(database)?
        .map(ReadRow::decode)
        .transpose()
        .map_err(TaskStoreError::from)
}

/// The task holding `dedupe_key`, after an insert that wrote nothing.
///
/// A holder that does not decode is reported as [`TaskStoreError::CorruptRow`] naming it and is
/// not quarantined: the unique key keeps the row, so enqueues with that key fail until an
/// operator repairs or deletes it.
async fn held_by(
    txn: &impl InTransaction,
    namespace: &ReverseDns,
    dedupe_key: Option<&str>,
) -> Result<TaskEnqueueOutcome<StoredTask>> {
    let holder = match dedupe_key {
        Some(key) => {
            let holding = || {
                Entity::find()
                    .filter(Column::Namespace.eq(namespace.as_str()))
                    .filter(Column::DedupeKey.eq(key))
            };
            match holding().one_for_share(txn).await {
                Ok(holder) => holder.map(Shared::into_row),
                // The holder is share-locked, but a value of its row does not read: name it.
                Err(error) if is_row_decode_failure(&error) => {
                    let id: Option<i64> = holding()
                        .select_only()
                        .column(Column::Id)
                        .into_tuple()
                        .one(txn)
                        .await
                        .map_err(database)?;
                    if let Some(id) = id {
                        return Err(UndecodableTask::unreadable(id).into());
                    }
                    None
                }
                Err(error) => return Err(database(error)),
            }
        }
        None => None,
    };
    let Some(holder) = holder else {
        // The insert skipped the row, yet no row holds its key: the holder was deleted in
        // between, or the id sequence lags behind an imported id. A retry inserts it.
        return Err(TaskStoreError::Database(DbError::Inferred {
            kind: DatabaseErrorKind::SerializationFailure,
            what: "the task insert wrote nothing, and no task holds its dedupe key",
        }));
    };
    Ok(TaskEnqueueOutcome::Deduplicated(StoredTask::decode(
        holder,
    )?))
}
