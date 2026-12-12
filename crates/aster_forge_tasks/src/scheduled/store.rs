//! Database-backed scheduled task catalog and claim store (feature `store`).

use std::time::Duration;

use aster_forge_db::DbError;
use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_db::retry::RetryConfig;
use aster_forge_db::schema::{ForgeStore, TableSpec, Verified};
use aster_forge_db::transaction::{Attempt, with_transaction_retrying};
use aster_forge_runtime::FencedWrite;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::{LATEST_STORABLE, TimestampProblem};
use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter, Set,
    sea_query::Expr,
};

use crate::scheduled::schedule::ScheduledTaskStore;
use crate::{
    ScheduledTaskCatalogEntry, ScheduledTaskClaim, ScheduledTaskClaimRenewal,
    ScheduledTaskClaimRequest, ScheduledTaskCompletion, ScheduledTaskEnsured,
};

mod complete;
pub(crate) mod entity;
mod reads;
#[cfg(feature = "test-support")]
mod test_support;

use entity::{ActiveModel, Column, Entity, Model};
pub use reads::{ScheduledTaskEvent, ScheduledTaskEventKind, ScheduledTaskStatus};
#[cfg(feature = "test-support")]
pub use test_support::ScheduledTaskSnapshot;

/// The tasks domain: the name of its migration set, the prefix of its migration entries
/// (`com.astercosm.forge.tasks/<entry>`) and [`ScheduledTaskDbStore`]'s `ForgeStore::DOMAIN`.
pub const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.tasks");

// The key's limits (namespace, name, id) are the key types' own; only these two values reach the
// store unvalidated.
const SCHEDULED_TASK_DISPLAY_NAME_MAX_LEN: usize = 191;

/// The value of a scheduled task request that [`ScheduledTaskStoreError::InvalidEntry`] refers to.
///
/// The task's namespace and name are not among them: a [`ScheduledTaskKey`](crate::ScheduledTaskKey)
/// is valid by construction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ScheduledTaskField {
    /// The operator-facing display name.
    DisplayName,
    /// The claim TTL.
    ClaimTtl,
    /// The next due timestamp of a completion: the store's reading plus the completion's
    /// interval.
    NextRunAt,
}

impl std::fmt::Display for ScheduledTaskField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::DisplayName => "scheduled task display name",
            Self::ClaimTtl => "scheduled task claim TTL",
            Self::NextRunAt => "scheduled task next run",
        })
    }
}

/// Why a [`ScheduledTaskField`] was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScheduledTaskFieldProblem {
    /// The value is empty or only whitespace.
    Empty,
    /// The value is longer than the column holds.
    TooLong {
        /// The maximum length in bytes.
        max_bytes: usize,
    },
    /// The duration is zero.
    Zero,
    /// The next due timestamp does not come after the claimed one.
    NotAfterScheduledAt,
}

impl std::fmt::Display for ScheduledTaskFieldProblem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => formatter.write_str("must not be empty"),
            Self::TooLong { max_bytes } => write!(formatter, "must be at most {max_bytes} bytes"),
            Self::Zero => formatter.write_str("must not be zero"),
            Self::NotAfterScheduledAt => {
                formatter.write_str("must be after the claimed scheduled time")
            }
        }
    }
}

/// Errors returned by [`ScheduledTaskDbStore`].
#[derive(Debug, thiserror::Error)]
pub enum ScheduledTaskStoreError {
    /// A request value was refused before the database was touched. Retrying the same request
    /// fails the same way, except a completion's [`ScheduledTaskField::NextRunAt`], which is
    /// derived from the store's reading.
    #[error("{field} {problem}")]
    InvalidEntry {
        /// The refused value.
        field: ScheduledTaskField,
        /// Why it was refused.
        problem: ScheduledTaskFieldProblem,
    },
    /// The claim TTL added to the store's reading passes the latest time every backend stores
    /// ([`LATEST_STORABLE`]).
    #[error("scheduled task claim expiry overflows the timestamp range")]
    ClaimExpiryOverflow,
    /// A completion's interval added to the store's reading passes the latest time every backend
    /// stores ([`LATEST_STORABLE`]). Nothing was written; the claim stays until it expires.
    #[error("scheduled task next run overflows the timestamp range")]
    NextRunOverflow,
    /// The store's clock reads a time no backend stores
    /// (a `Clock` reading). Nothing was written.
    #[error("the scheduled task store's clock reads an unstorable time")]
    Clock(#[source] TimestampProblem),
    /// A database operation failed. The driver's text stays in the source, with Forge's
    /// classification ([`DbError::is_retryable`], [`DbError::database_error_kind`]).
    #[error("the scheduled task database operation failed")]
    Database(#[from] DbError),
}

impl ScheduledTaskStoreError {
    const fn invalid(field: ScheduledTaskField, problem: ScheduledTaskFieldProblem) -> Self {
        Self::InvalidEntry { field, problem }
    }

    /// Whether the completion's transaction rolled back for a deadlock or a serialization
    /// failure, which a new transaction may not meet.
    fn is_retryable(&self) -> bool {
        matches!(self, Self::Database(error) if error.is_retryable())
    }
}

type Result<T> = std::result::Result<T, ScheduledTaskStoreError>;

/// SeaORM-backed scheduled task store over `aster_forge_scheduled_tasks` and
/// `aster_forge_scheduled_task_events`.
///
/// Built once at startup with [`ForgeStore::connect`] from the `ForgeReady` that
/// `aster_forge_db_migration::run_product_migrations` (with `aster_forge_tasks::migrations()`
/// extended) or a `SchemaPreflight` requiring this store returns, and
/// cloned into [`LeasedScheduledRuntimeConfig`](crate::LeasedScheduledRuntimeConfig). It never
/// checks the schema again.
///
/// There is no other constructor, and the entity is not public:
///
/// ```compile_fail,E0599
/// fn build(db: sea_orm::DatabaseConnection) -> aster_forge_tasks::ScheduledTaskDbStore {
///     aster_forge_tasks::ScheduledTaskDbStore::new(db)
/// }
/// ```
///
/// ```compile_fail,E0425
/// let _ = aster_forge_tasks::Entity;
/// ```
///
/// ```compile_fail,E0425
/// fn row(_: aster_forge_tasks::Model) {}
/// ```
///
/// Scheduled task rows persist product runtime schedules across process restarts and coordinate
/// due-work claims across service instances. The table `aster_forge_scheduled_tasks` belongs to
/// this crate's domain ([`DOMAIN`]): its entity is crate-private, its migration entries are
/// `crate::migrations()` (feature `migrations`), and products reach it only through
/// [`ScheduledTaskDbStore`], built from a verified `ForgeReady`. Product crates own task names,
/// intervals and execution bodies; the store keeps each task's run status and its events
/// ([`Self::statuses`], [`Self::events`]).
///
/// The store reads its clock (the one set on the `ForgeReady` it was connected from) once per
/// call. An ensure, claim, renewal or release is one autocommitted statement that takes no lock
/// first, so no lock witness precedes the reading: it is [`Clock::now_unlocked`] with
/// [`WaitBound::RowLocksOf`] the other writes of the same row (single statements, and a
/// completion's short transaction). A completion reads it after it locked the task's row.
#[derive(Clone, Debug)]
pub struct ScheduledTaskDbStore {
    db: DatabaseConnection,
    clock: Clock,
}

impl ForgeStore for ScheduledTaskDbStore {
    const DOMAIN: ReverseDns = DOMAIN;
    type Config = ();

    fn tables() -> Vec<TableSpec> {
        vec![
            TableSpec::of::<Entity>(),
            TableSpec::of::<entity::event::Entity>(),
        ]
    }

    fn assemble(proof: Verified<Self>, (): ()) -> Self {
        let (db, clock) = proof.into_parts();
        Self { db, clock }
    }
}

#[async_trait::async_trait]
impl ScheduledTaskStore for ScheduledTaskDbStore {
    type Error = ScheduledTaskStoreError;

    fn clock(&self) -> &Clock {
        &self.clock
    }

    async fn ensure_scheduled_task(
        &self,
        entry: ScheduledTaskCatalogEntry<'_>,
    ) -> std::result::Result<ScheduledTaskEnsured, Self::Error> {
        Self::ensure_scheduled_task(self, entry).await
    }

    async fn claim_scheduled_task(
        &self,
        request: ScheduledTaskClaimRequest<'_>,
    ) -> std::result::Result<Option<ScheduledTaskClaim>, Self::Error> {
        Self::claim_scheduled_task(self, request).await
    }

    async fn renew_scheduled_task_claim(
        &self,
        renewal: ScheduledTaskClaimRenewal<'_>,
    ) -> std::result::Result<FencedWrite, Self::Error> {
        Self::renew_scheduled_task_claim(self, renewal).await
    }

    async fn release_scheduled_task_claim(
        &self,
        claim: &ScheduledTaskClaim,
    ) -> std::result::Result<FencedWrite, Self::Error> {
        Self::release_scheduled_task_claim(self, claim).await
    }

    async fn complete_scheduled_task(
        &self,
        completion: ScheduledTaskCompletion,
    ) -> std::result::Result<FencedWrite, Self::Error> {
        Self::complete_scheduled_task(self, completion).await
    }
}

impl ScheduledTaskDbStore {
    /// The reading a call is dated with, taken before its statements (see the
    /// [module documentation](self)).
    fn reading(&self) -> Result<DateTime<Utc>> {
        self.clock
            .now_unlocked(WaitBound::RowLocksOf(
                "a single-statement ensure, claim, renewal or release of the same task, or a \
                 completion's transaction on its row",
            ))
            .map_err(ScheduledTaskStoreError::Clock)
    }

    /// Ensures one product scheduled task is present in the catalog, with the entry's display
    /// name; returns whether this call added it. A task the catalog does not hold yet is due at
    /// once: its first due time is the store's reading.
    ///
    /// # Errors
    ///
    /// Returns [`ScheduledTaskStoreError`] for an invalid entry, a clock reading or a database
    /// failure.
    pub async fn ensure_scheduled_task(
        &self,
        entry: ScheduledTaskCatalogEntry<'_>,
    ) -> Result<ScheduledTaskEnsured> {
        validate_catalog_entry(entry)?;
        ensure_task(&self.db, entry, self.reading()?).await
    }

    /// Attempts to claim one due scheduled task firing. `None` when the task is not due, another
    /// runtime holds a fresh claim, or the catalog does not hold the task.
    ///
    /// # Errors
    ///
    /// Returns [`ScheduledTaskStoreError`] for an invalid request, a clock reading or a database
    /// failure.
    pub async fn claim_scheduled_task(
        &self,
        request: ScheduledTaskClaimRequest<'_>,
    ) -> Result<Option<ScheduledTaskClaim>> {
        validate_claim_request(request)?;
        claim_due(&self.db, request, self.reading()?).await
    }

    /// Renews an owned claim while the task body is still running. [`FencedWrite::Fenced`] when
    /// the claim is no longer this owner's.
    ///
    /// # Errors
    ///
    /// Returns [`ScheduledTaskStoreError`] for an invalid renewal, a clock reading or a database
    /// failure.
    pub async fn renew_scheduled_task_claim(
        &self,
        renewal: ScheduledTaskClaimRenewal<'_>,
    ) -> Result<FencedWrite> {
        validate_renewal(&renewal)?;
        renew_claim(&self.db, renewal, self.reading()?).await
    }

    /// Releases an owned claim whose task body never started.
    ///
    /// Clears the claim under the completion ownership predicate (task id,
    /// owner id, claim timestamp) and keeps `next_run_at`, so the same firing
    /// is immediately claimable again; a claim another runtime took over is
    /// left alone ([`FencedWrite::Fenced`]).
    ///
    /// # Errors
    ///
    /// Returns [`ScheduledTaskStoreError`] for a clock reading or a database failure.
    pub async fn release_scheduled_task_claim(
        &self,
        claim: &ScheduledTaskClaim,
    ) -> Result<FencedWrite> {
        release_claim(&self.db, claim, self.reading()?).await
    }

    /// Completes a claimed firing with its run's outcome, in one transaction that holds the
    /// task's row lock: when the row still holds this claim (owner and claim time), it applies
    /// [`ScheduledRunState::next`](crate::ScheduledRunState::next) to the stored run status,
    /// writes the new status, clears the claim, sets the next due time to the store's reading
    /// (taken after the lock) plus the completion's interval, and appends the events the
    /// transition returns. A claim that moved on ([`FencedWrite::Fenced`]) writes nothing:
    /// neither the status nor an event. A deadlock or serialization failure runs it again.
    ///
    /// # Errors
    ///
    /// Returns [`ScheduledTaskStoreError`] for a next due time that overflows or does not pass
    /// the claimed one, a clock reading or a database failure; nothing is written then.
    pub async fn complete_scheduled_task(
        &self,
        completion: ScheduledTaskCompletion,
    ) -> Result<FencedWrite> {
        with_transaction_retrying(
            &self.db,
            &RetryConfig::deadlock(),
            |Attempt { txn, .. }| Box::pin(complete::complete_in(txn, &self.clock, &completion)),
            ScheduledTaskStoreError::is_retryable,
        )
        .await
    }
}

/// Reads the task's row. A row that is there gets its display name refreshed when it changed, and
/// keeps its schedule. A missing one is inserted, due at `now`, the store's reading. Returns
/// whether this call inserted it.
///
/// The read comes first (#449): an `INSERT` that finds the row fails, which `PostgreSQL` logs as
/// an error and leaves a dead tuple for. Nothing after the insert touches the database (#211):
/// `ActiveModel::insert` would read the row back on backends without `RETURNING`, and a failure of
/// that read reported a catalogued task as failed. An insert that fails after all lost the race
/// against another runtime's first ensure, if the row is there now.
async fn ensure_task(
    db: &DatabaseConnection,
    entry: ScheduledTaskCatalogEntry<'_>,
    now: DateTime<Utc>,
) -> Result<ScheduledTaskEnsured> {
    let task_id = entry.key.id();
    if let Some(existing) = find_task(db, &task_id).await? {
        refresh_display_name(db, existing, entry, now).await?;
        return Ok(ScheduledTaskEnsured::Present);
    }
    // Test hook: no row was read, and the insert has not run.
    aster_forge_db::pause_point!("scheduled_task_ensure.before_insert");
    let inserted = Entity::insert(ActiveModel {
        task_id: Set(task_id.clone()),
        namespace: Set(entry.key.namespace().as_str().to_owned()),
        task_name: Set(entry.key.name().as_str().to_owned()),
        display_name: Set(entry.display_name.to_string()),
        next_run_at: Set(now),
        claim_owner_id: Set(None),
        claim_expires_at: Set(None),
        last_claimed_at: Set(None),
        last_finished_at: Set(None),
        consecutive_failures: Set(0),
        failing_since: Set(None),
        last_error_code: Set(None),
        last_error: Set(None),
        last_worked_at: Set(None),
        last_summary: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
    })
    .exec_without_returning(db)
    .await;

    match inserted {
        Ok(_) => {
            // Test hook: the row is written (autocommitted). Nothing after this point may touch
            // the database, or its failure would report a catalogued task as failed.
            aster_forge_db::pause_point!("scheduled_task_ensure.after_insert");
            Ok(ScheduledTaskEnsured::Added)
        }
        Err(insert_error) => match find_task(db, &task_id).await? {
            Some(existing) => {
                refresh_display_name(db, existing, entry, now).await?;
                Ok(ScheduledTaskEnsured::Present)
            }
            None => Err(DbError::from(insert_error).into()),
        },
    }
}

async fn find_task(db: &DatabaseConnection, task_id: &str) -> Result<Option<Model>> {
    Ok(Entity::find_by_id(task_id.to_owned())
        .one(db)
        .await
        .map_err(DbError::from)?)
}

async fn refresh_display_name(
    db: &DatabaseConnection,
    existing: Model,
    entry: ScheduledTaskCatalogEntry<'_>,
    now: DateTime<Utc>,
) -> Result<()> {
    if existing.display_name == entry.display_name {
        return Ok(());
    }

    update_one(&existing.task_id)
        .col_expr(
            Column::DisplayName,
            Expr::value(entry.display_name.to_string()),
        )
        .col_expr(Column::UpdatedAt, Expr::value(now))
        .exec(db)
        .await
        .map_err(DbError::from)?;
    Ok(())
}

/// Claims the firing with one conditional `UPDATE`. The due time it claimed comes back with
/// `RETURNING`; `MySQL` has none, so the row is read first there and the update also requires the
/// due time that was read.
async fn claim_due(
    db: &DatabaseConnection,
    request: ScheduledTaskClaimRequest<'_>,
    now: DateTime<Utc>,
) -> Result<Option<ScheduledTaskClaim>> {
    let task_id = request.key.id();
    let claim_expires_at = claim_expiry(now, request.claim_ttl)?;
    let claim_available = Condition::any()
        .add(Column::ClaimOwnerId.is_null())
        .add(Column::ClaimExpiresAt.is_null())
        .add(Column::ClaimExpiresAt.lte(now));
    let update = update_one(&task_id)
        .col_expr(
            Column::ClaimOwnerId,
            Expr::value(Some(request.owner_id.as_str())),
        )
        .col_expr(Column::ClaimExpiresAt, Expr::value(Some(claim_expires_at)))
        .col_expr(Column::LastClaimedAt, Expr::value(Some(now)))
        .col_expr(Column::UpdatedAt, Expr::value(now))
        .filter(Column::NextRunAt.lte(now))
        .filter(claim_available);

    let scheduled_at = if db.support_returning() {
        update
            .exec_with_returning(db)
            .await
            .map_err(DbError::from)?
            .pop()
            .map(|claimed| claimed.next_run_at)
    } else {
        let due = find_task(db, &task_id)
            .await?
            .filter(|task| task.next_run_at <= now && !is_claim_fresh(task, now));
        let Some(due) = due else {
            return Ok(None);
        };
        // Test hook: the row was read as due, and the update has not run.
        aster_forge_db::pause_point!("scheduled_task_claim.after_read");
        let claimed = update
            .filter(Column::NextRunAt.eq(due.next_run_at))
            .exec(db)
            .await
            .map_err(DbError::from)?;
        (claimed.rows_affected == 1).then_some(due.next_run_at)
    };

    Ok(scheduled_at.map(|scheduled_at| ScheduledTaskClaim {
        key: request.key.clone(),
        owner_id: request.owner_id.clone(),
        scheduled_at,
        claimed_at: now,
        claim_expires_at,
    }))
}

async fn renew_claim(
    db: &DatabaseConnection,
    renewal: ScheduledTaskClaimRenewal<'_>,
    now: DateTime<Utc>,
) -> Result<FencedWrite> {
    let claim_expires_at = claim_expiry(now, renewal.claim_ttl)?;
    // The owner + claim-timestamp predicate matches completion: a firing another
    // runtime reclaimed (new owner or newer last_claimed_at) can never be revived.
    let update = update_one(&renewal.claim.key.id())
        .col_expr(Column::ClaimExpiresAt, Expr::value(Some(claim_expires_at)))
        .col_expr(Column::UpdatedAt, Expr::value(now))
        .filter(Column::ClaimOwnerId.eq(renewal.claim.owner_id.as_str()))
        .filter(Column::LastClaimedAt.eq(renewal.claim.claimed_at))
        .exec(db)
        .await
        .map_err(DbError::from)?;

    Ok(fenced(update.rows_affected))
}

async fn release_claim(
    db: &DatabaseConnection,
    claim: &ScheduledTaskClaim,
    now: DateTime<Utc>,
) -> Result<FencedWrite> {
    let update = update_one(&claim.key.id())
        .col_expr(Column::ClaimOwnerId, Expr::value(Option::<String>::None))
        .col_expr(
            Column::ClaimExpiresAt,
            Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
        )
        .col_expr(Column::UpdatedAt, Expr::value(now))
        .filter(Column::ClaimOwnerId.eq(claim.owner_id.as_str()))
        .filter(Column::LastClaimedAt.eq(claim.claimed_at))
        .exec(db)
        .await
        .map_err(DbError::from)?;

    Ok(fenced(update.rows_affected))
}

/// The `UPDATE` of the one task row `task_id`, by its full primary key, to which a caller adds its
/// columns and its fence. Every write of a task row goes through it, under #543's one-row
/// exemption: an ensure, claim, renewal or release runs it as one statement on the pool, so it
/// locks that row only; a completion runs it in its own transaction, under the row lock it took
/// first (`complete::complete_in`). No write of this store touches more than one row.
pub(super) fn update_one(task_id: &str) -> sea_orm::UpdateMany<Entity> {
    #[expect(
        clippy::disallowed_methods,
        reason = "#543 one-row exemption: one statement by the full primary key, on the pool or \
                  under the row lock the completion holds"
    )]
    let update = Entity::update_many();
    update.filter(Column::TaskId.eq(task_id))
}

/// A write by the claim's fence: applied when it matched the one row.
const fn fenced(rows_affected: u64) -> FencedWrite {
    if rows_affected == 1 {
        FencedWrite::Applied
    } else {
        FencedWrite::Fenced
    }
}

fn is_claim_fresh(model: &Model, now: chrono::DateTime<chrono::Utc>) -> bool {
    matches!(
        (&model.claim_owner_id, model.claim_expires_at),
        (Some(_), Some(expires_at)) if expires_at > now
    )
}

/// `now + claim_ttl` (see [`after`]), so an accepted (non-zero) TTL always ends after `now` and no
/// other runtime can claim the firing at the same reading; an expiry past [`LATEST_STORABLE`] (or
/// `chrono`'s range) is [`ScheduledTaskStoreError::ClaimExpiryOverflow`].
fn claim_expiry(now: DateTime<Utc>, claim_ttl: Duration) -> Result<DateTime<Utc>> {
    after(now, claim_ttl).ok_or(ScheduledTaskStoreError::ClaimExpiryOverflow)
}

/// `now + duration` with the duration rounded **up** to whole microseconds (the stored
/// precision), or `None` past [`LATEST_STORABLE`] (or `chrono`'s range).
fn after(now: DateTime<Utc>, duration: Duration) -> Option<DateTime<Utc>> {
    i64::try_from(duration.as_nanos().div_ceil(1_000))
        .ok()
        .map(chrono::Duration::microseconds)
        .and_then(|duration| now.checked_add_signed(duration))
        .filter(|time| *time <= LATEST_STORABLE)
}

fn validate_catalog_entry(entry: ScheduledTaskCatalogEntry<'_>) -> Result<()> {
    validate_non_empty(ScheduledTaskField::DisplayName, entry.display_name)?;
    validate_max_len(
        ScheduledTaskField::DisplayName,
        entry.display_name,
        SCHEDULED_TASK_DISPLAY_NAME_MAX_LEN,
    )
}

/// The owner id is a `RuntimeId`, valid by construction and shorter than the column.
fn validate_claim_request(request: ScheduledTaskClaimRequest<'_>) -> Result<()> {
    validate_non_zero_ttl(request.claim_ttl)
}

/// The next due time must pass the claimed one, or the completed firing would be due again at
/// once. It does unless the store's clock reads behind the clock that dated the firing by more
/// than the interval (or the interval is zero and the reading has not moved).
fn validate_next_run(claim: &ScheduledTaskClaim, next_run_at: DateTime<Utc>) -> Result<()> {
    if next_run_at <= claim.scheduled_at {
        return Err(ScheduledTaskStoreError::invalid(
            ScheduledTaskField::NextRunAt,
            ScheduledTaskFieldProblem::NotAfterScheduledAt,
        ));
    }
    Ok(())
}

fn validate_renewal(renewal: &ScheduledTaskClaimRenewal<'_>) -> Result<()> {
    validate_non_zero_ttl(renewal.claim_ttl)
}

fn validate_non_zero_ttl(claim_ttl: Duration) -> Result<()> {
    if claim_ttl.is_zero() {
        return Err(ScheduledTaskStoreError::invalid(
            ScheduledTaskField::ClaimTtl,
            ScheduledTaskFieldProblem::Zero,
        ));
    }
    Ok(())
}

fn validate_non_empty(field: ScheduledTaskField, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        return Err(ScheduledTaskStoreError::invalid(
            field,
            ScheduledTaskFieldProblem::Empty,
        ));
    }
    Ok(())
}

fn validate_max_len(field: ScheduledTaskField, value: &str, max_bytes: usize) -> Result<()> {
    if value.len() > max_bytes {
        return Err(ScheduledTaskStoreError::invalid(
            field,
            ScheduledTaskFieldProblem::TooLong { max_bytes },
        ));
    }
    Ok(())
}

#[cfg(all(test, feature = "migrations"))]
mod tests;
