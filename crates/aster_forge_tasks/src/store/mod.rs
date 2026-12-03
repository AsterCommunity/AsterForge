//! Database-backed scheduled task catalog and claim store (feature `store`).
//!
//! Scheduled task rows persist product runtime schedules across process restarts and coordinate
//! due-work claims across service instances. The table `aster_forge_scheduled_tasks` belongs to
//! this crate's domain ([`DOMAIN`]): its entity is crate-private, its migration entries are
//! `crate::migrations()` (feature `migrations`), and products reach it only through
//! [`ScheduledTaskDbStore`], the [`ScheduledTaskStore`] implementation built from a verified
//! `ForgeReady`. The name keeps the `Db` suffix because [`ScheduledTaskStore`] is the
//! backend-neutral contract; this is its database implementation. Product crates still own task
//! names, intervals, execution bodies, and outcome records.

use std::time::Duration;

use aster_forge_db::DbError;
use aster_forge_db::schema::{ForgeStore, ReverseDns, TableSpec, Verified};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, DatabaseConnection, EntityTrait, QueryFilter, Set,
    sea_query::Expr,
};

use crate::{
    ScheduledTaskCatalogEntry, ScheduledTaskClaim, ScheduledTaskClaimRenewal,
    ScheduledTaskClaimRequest, ScheduledTaskCompletion, ScheduledTaskStore,
};

pub(crate) mod entity;

use entity::{ActiveModel, Column, Entity, Model};

/// The tasks domain: the name of its migration set, the prefix of its migration entries
/// (`com.astercosm.forge.tasks/<entry>`) and [`ScheduledTaskDbStore`]'s `ForgeStore::DOMAIN`.
pub const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.tasks");

const SCHEDULED_TASK_ID_MAX_LEN: usize = 191;
const SCHEDULED_TASK_NAMESPACE_MAX_LEN: usize = 64;
const SCHEDULED_TASK_NAME_MAX_LEN: usize = 128;
const SCHEDULED_TASK_DISPLAY_NAME_MAX_LEN: usize = 191;
const SCHEDULED_TASK_OWNER_ID_MAX_LEN: usize = 191;

/// The value of a scheduled task request that [`ScheduledTaskStoreError::InvalidEntry`] refers to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ScheduledTaskField {
    /// The product namespace.
    Namespace,
    /// The stable task name.
    TaskName,
    /// The operator-facing display name.
    DisplayName,
    /// The runtime owner id of a claim.
    OwnerId,
    /// The row id `<namespace>:<task name>`.
    TaskId,
    /// The claim TTL.
    ClaimTtl,
    /// The next due timestamp of a completion.
    NextRunAt,
}

impl std::fmt::Display for ScheduledTaskField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Namespace => "scheduled task namespace",
            Self::TaskName => "scheduled task name",
            Self::DisplayName => "scheduled task display name",
            Self::OwnerId => "scheduled task owner id",
            Self::TaskId => "scheduled task id",
            Self::ClaimTtl => "scheduled task claim TTL",
            Self::NextRunAt => "scheduled task next run",
        })
    }
}

/// Why a [`ScheduledTaskField`] was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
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
#[non_exhaustive]
pub enum ScheduledTaskStoreError {
    /// A request value was refused before the database was touched. Retrying the same request
    /// fails the same way.
    #[error("{field} {problem}")]
    InvalidEntry {
        /// The refused value.
        field: ScheduledTaskField,
        /// Why it was refused.
        problem: ScheduledTaskFieldProblem,
    },
    /// The claim TTL added to the request time leaves the timestamp range.
    #[error("scheduled task claim expiry overflows the timestamp range")]
    ClaimExpiryOverflow,
    /// A database operation failed. The driver's text stays in the source, with Forge's
    /// classification ([`DbError::is_retryable`], [`DbError::database_error_kind`]).
    #[error("the scheduled task database operation failed")]
    Database(#[source] DbError),
}

impl From<DbError> for ScheduledTaskStoreError {
    fn from(error: DbError) -> Self {
        Self::Database(error)
    }
}

impl ScheduledTaskStoreError {
    /// The database failure, when this is one: its retry classification and driver kind.
    #[must_use]
    pub const fn database_error(&self) -> Option<&DbError> {
        match self {
            Self::Database(error) => Some(error),
            Self::InvalidEntry { .. } | Self::ClaimExpiryOverflow => None,
        }
    }

    const fn invalid(field: ScheduledTaskField, problem: ScheduledTaskFieldProblem) -> Self {
        Self::InvalidEntry { field, problem }
    }
}

type Result<T> = std::result::Result<T, ScheduledTaskStoreError>;

/// SeaORM-backed scheduled task store over `aster_forge_scheduled_tasks`.
///
/// Built once at startup with [`ForgeStore::connect`] from the `ForgeReady` that
/// `aster_forge_db_migration::run_product_migrations` (with `aster_forge_tasks::migrations()`
/// extended) or a `SchemaPreflight` requiring this store returns, and
/// cloned into [`LeasedScheduledRuntimeConfig`](crate::LeasedScheduledRuntimeConfig). Its methods
/// are the [`ScheduledTaskStore`] trait; it never checks the schema again.
///
/// There is no other constructor, and the entity is not public:
///
/// ```compile_fail,E0599
/// fn build(db: sea_orm::DatabaseConnection) -> aster_forge_tasks::ScheduledTaskDbStore {
///     aster_forge_tasks::ScheduledTaskDbStore::new(db)
/// }
/// ```
///
/// ```compile_fail,E0603
/// let _ = aster_forge_tasks::store::entity::Entity;
/// ```
///
/// ```compile_fail,E0425
/// let _ = aster_forge_tasks::Entity;
/// ```
///
/// ```compile_fail,E0412
/// fn row(_: aster_forge_tasks::Model) {}
/// ```
#[derive(Clone, Debug)]
pub struct ScheduledTaskDbStore {
    db: DatabaseConnection,
}

impl ForgeStore for ScheduledTaskDbStore {
    const DOMAIN: ReverseDns = DOMAIN;
    type Config = ();

    fn tables() -> Vec<TableSpec> {
        vec![TableSpec::of::<Entity>()]
    }

    fn assemble(proof: Verified<Self>, (): ()) -> Self {
        Self {
            db: proof.into_connection(),
        }
    }
}

#[async_trait::async_trait]
impl ScheduledTaskStore for ScheduledTaskDbStore {
    type Error = ScheduledTaskStoreError;

    async fn ensure_scheduled_task(
        &self,
        entry: ScheduledTaskCatalogEntry<'_>,
    ) -> std::result::Result<(), Self::Error> {
        self.ensure_task(entry).await.map(|_| ())
    }

    async fn claim_scheduled_task(
        &self,
        request: ScheduledTaskClaimRequest<'_>,
    ) -> std::result::Result<Option<ScheduledTaskClaim>, Self::Error> {
        self.claim_due(request).await
    }

    async fn renew_scheduled_task_claim(
        &self,
        renewal: ScheduledTaskClaimRenewal<'_>,
    ) -> std::result::Result<bool, Self::Error> {
        self.renew_claim(renewal).await
    }

    async fn release_scheduled_task_claim(
        &self,
        claim: &ScheduledTaskClaim,
        now: chrono::DateTime<chrono::Utc>,
    ) -> std::result::Result<bool, Self::Error> {
        self.release_claim(claim, now).await
    }

    async fn complete_scheduled_task(
        &self,
        completion: ScheduledTaskCompletion,
    ) -> std::result::Result<bool, Self::Error> {
        self.complete_claim(completion).await
    }
}

impl ScheduledTaskDbStore {
    /// Ensures one product scheduled task is present in the catalog and returns its row.
    async fn ensure_task(&self, entry: ScheduledTaskCatalogEntry<'_>) -> Result<Model> {
        ensure_task(&self.db, entry).await
    }

    /// Attempts to claim one due scheduled task firing.
    async fn claim_due(
        &self,
        request: ScheduledTaskClaimRequest<'_>,
    ) -> Result<Option<ScheduledTaskClaim>> {
        claim_due(&self.db, request).await
    }

    /// Renews an owned claim while the task body is still running.
    async fn renew_claim(&self, renewal: ScheduledTaskClaimRenewal<'_>) -> Result<bool> {
        renew_claim(&self.db, renewal).await
    }

    /// Releases an owned claim whose task body never started.
    ///
    /// Clears the claim under the completion ownership predicate (task id,
    /// owner id, claim timestamp) and keeps `next_run_at`, so the same firing
    /// is immediately claimable again; a claim another runtime took over is
    /// left alone. Returns whether the claim was released.
    async fn release_claim(
        &self,
        claim: &ScheduledTaskClaim,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool> {
        release_claim(&self.db, claim, now).await
    }

    /// Completes a claimed firing and advances the next due timestamp.
    async fn complete_claim(&self, completion: ScheduledTaskCompletion) -> Result<bool> {
        complete_claim(&self.db, completion).await
    }
}

async fn ensure_task(
    db: &DatabaseConnection,
    entry: ScheduledTaskCatalogEntry<'_>,
) -> Result<Model> {
    validate_catalog_entry(entry)?;
    let task_id = scheduled_task_row_id(entry.namespace, entry.task_name)?;
    let insert_result = ActiveModel {
        task_id: Set(task_id.clone()),
        namespace: Set(entry.namespace.to_string()),
        task_name: Set(entry.task_name.to_string()),
        display_name: Set(entry.display_name.to_string()),
        next_run_at: Set(entry.first_run_at),
        claim_owner_id: Set(None),
        claim_expires_at: Set(None),
        last_claimed_at: Set(None),
        last_finished_at: Set(None),
        created_at: Set(entry.first_run_at),
        updated_at: Set(entry.first_run_at),
    }
    .insert(db)
    .await;

    match insert_result {
        Ok(model) => Ok(model),
        Err(insert_error) => refresh_existing_task(db, task_id, entry, insert_error).await,
    }
}

async fn refresh_existing_task(
    db: &DatabaseConnection,
    task_id: String,
    entry: ScheduledTaskCatalogEntry<'_>,
    insert_error: sea_orm::DbErr,
) -> Result<Model> {
    let existing = Entity::find_by_id(task_id.clone())
        .one(db)
        .await
        .map_err(DbError::from)?;
    let Some(existing) = existing else {
        return Err(DbError::from(insert_error).into());
    };
    if existing.display_name == entry.display_name {
        return Ok(existing);
    }

    Entity::update_many()
        .col_expr(
            Column::DisplayName,
            Expr::value(entry.display_name.to_string()),
        )
        .col_expr(Column::UpdatedAt, Expr::value(entry.first_run_at))
        .filter(Column::TaskId.eq(task_id.clone()))
        .exec(db)
        .await
        .map_err(DbError::from)?;

    Ok(Entity::find_by_id(task_id)
        .one(db)
        .await
        .map_err(DbError::from)?
        .ok_or_else(|| DbError::database_operation("scheduled task disappeared after update"))?)
}

async fn claim_due(
    db: &DatabaseConnection,
    request: ScheduledTaskClaimRequest<'_>,
) -> Result<Option<ScheduledTaskClaim>> {
    validate_claim_request(request)?;
    let task_id = scheduled_task_row_id(request.namespace, request.task_name)?;
    let Some(existing) = Entity::find_by_id(task_id.clone())
        .one(db)
        .await
        .map_err(DbError::from)?
    else {
        return Ok(None);
    };

    if existing.next_run_at > request.now {
        return Ok(None);
    }
    if is_claim_fresh(&existing, request.now) {
        return Ok(None);
    }

    let claim_expires_at = claim_expiry(request.now, request.claim_ttl)?;
    let claim_available = Condition::any()
        .add(Column::ClaimOwnerId.is_null())
        .add(Column::ClaimExpiresAt.is_null())
        .add(Column::ClaimExpiresAt.lte(request.now));
    let update = Entity::update_many()
        .col_expr(
            Column::ClaimOwnerId,
            Expr::value(Some(request.owner_id.to_string())),
        )
        .col_expr(Column::ClaimExpiresAt, Expr::value(Some(claim_expires_at)))
        .col_expr(Column::LastClaimedAt, Expr::value(Some(request.now)))
        .col_expr(Column::UpdatedAt, Expr::value(request.now))
        .filter(Column::TaskId.eq(task_id.clone()))
        .filter(Column::NextRunAt.eq(existing.next_run_at))
        .filter(Column::NextRunAt.lte(request.now))
        .filter(claim_available)
        .exec(db)
        .await
        .map_err(DbError::from)?;

    if update.rows_affected != 1 {
        return Ok(None);
    }

    Ok(Some(ScheduledTaskClaim {
        task_id,
        namespace: existing.namespace,
        task_name: existing.task_name,
        owner_id: request.owner_id.to_string(),
        scheduled_at: existing.next_run_at,
        claimed_at: request.now,
        claim_expires_at,
    }))
}

async fn renew_claim(
    db: &DatabaseConnection,
    renewal: ScheduledTaskClaimRenewal<'_>,
) -> Result<bool> {
    validate_renewal(&renewal)?;
    let claim_expires_at = claim_expiry(renewal.now, renewal.claim_ttl)?;
    // The owner + claim-timestamp predicate matches completion: a firing another
    // runtime reclaimed (new owner or newer last_claimed_at) can never be revived.
    let update = Entity::update_many()
        .col_expr(Column::ClaimExpiresAt, Expr::value(Some(claim_expires_at)))
        .col_expr(Column::UpdatedAt, Expr::value(renewal.now))
        .filter(Column::TaskId.eq(renewal.claim.task_id.clone()))
        .filter(Column::ClaimOwnerId.eq(renewal.claim.owner_id.clone()))
        .filter(Column::LastClaimedAt.eq(renewal.claim.claimed_at))
        .exec(db)
        .await
        .map_err(DbError::from)?;

    Ok(update.rows_affected == 1)
}

async fn release_claim(
    db: &DatabaseConnection,
    claim: &ScheduledTaskClaim,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<bool> {
    let update = Entity::update_many()
        .col_expr(Column::ClaimOwnerId, Expr::value(Option::<String>::None))
        .col_expr(
            Column::ClaimExpiresAt,
            Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
        )
        .col_expr(Column::UpdatedAt, Expr::value(now))
        .filter(Column::TaskId.eq(claim.task_id.clone()))
        .filter(Column::ClaimOwnerId.eq(claim.owner_id.clone()))
        .filter(Column::LastClaimedAt.eq(claim.claimed_at))
        .exec(db)
        .await
        .map_err(DbError::from)?;

    Ok(update.rows_affected == 1)
}

async fn complete_claim(
    db: &DatabaseConnection,
    completion: ScheduledTaskCompletion,
) -> Result<bool> {
    validate_completion(&completion)?;
    let update = Entity::update_many()
        .col_expr(Column::NextRunAt, Expr::value(completion.next_run_at))
        .col_expr(Column::ClaimOwnerId, Expr::value(Option::<String>::None))
        .col_expr(
            Column::ClaimExpiresAt,
            Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
        )
        .col_expr(
            Column::LastFinishedAt,
            Expr::value(Some(completion.finished_at)),
        )
        .col_expr(Column::UpdatedAt, Expr::value(completion.finished_at))
        .filter(Column::TaskId.eq(completion.claim.task_id))
        .filter(Column::ClaimOwnerId.eq(completion.claim.owner_id))
        .filter(Column::LastClaimedAt.eq(completion.claim.claimed_at))
        .exec(db)
        .await
        .map_err(DbError::from)?;

    Ok(update.rows_affected == 1)
}

fn is_claim_fresh(model: &Model, now: chrono::DateTime<chrono::Utc>) -> bool {
    matches!(
        (&model.claim_owner_id, model.claim_expires_at),
        (Some(_), Some(expires_at)) if expires_at > now
    )
}

/// `now + claim_ttl`; a TTL that leaves the timestamp range (in `chrono` or after the addition)
/// is [`ScheduledTaskStoreError::ClaimExpiryOverflow`].
fn claim_expiry(
    now: chrono::DateTime<chrono::Utc>,
    claim_ttl: Duration,
) -> Result<chrono::DateTime<chrono::Utc>> {
    chrono::Duration::from_std(claim_ttl)
        .ok()
        .and_then(|ttl| now.checked_add_signed(ttl))
        .ok_or(ScheduledTaskStoreError::ClaimExpiryOverflow)
}

fn scheduled_task_row_id(namespace: &str, task_name: &str) -> Result<String> {
    let task_id = format!("{namespace}:{task_name}");
    if task_id.len() > SCHEDULED_TASK_ID_MAX_LEN {
        return Err(ScheduledTaskStoreError::invalid(
            ScheduledTaskField::TaskId,
            ScheduledTaskFieldProblem::TooLong {
                max_bytes: SCHEDULED_TASK_ID_MAX_LEN,
            },
        ));
    }
    Ok(task_id)
}

fn validate_catalog_entry(entry: ScheduledTaskCatalogEntry<'_>) -> Result<()> {
    validate_non_empty(ScheduledTaskField::Namespace, entry.namespace)?;
    validate_non_empty(ScheduledTaskField::TaskName, entry.task_name)?;
    validate_non_empty(ScheduledTaskField::DisplayName, entry.display_name)?;
    validate_max_len(
        ScheduledTaskField::Namespace,
        entry.namespace,
        SCHEDULED_TASK_NAMESPACE_MAX_LEN,
    )?;
    validate_max_len(
        ScheduledTaskField::TaskName,
        entry.task_name,
        SCHEDULED_TASK_NAME_MAX_LEN,
    )?;
    validate_max_len(
        ScheduledTaskField::DisplayName,
        entry.display_name,
        SCHEDULED_TASK_DISPLAY_NAME_MAX_LEN,
    )
}

fn validate_claim_request(request: ScheduledTaskClaimRequest<'_>) -> Result<()> {
    validate_non_empty(ScheduledTaskField::OwnerId, request.owner_id)?;
    validate_max_len(
        ScheduledTaskField::OwnerId,
        request.owner_id,
        SCHEDULED_TASK_OWNER_ID_MAX_LEN,
    )?;
    validate_max_len(
        ScheduledTaskField::Namespace,
        request.namespace,
        SCHEDULED_TASK_NAMESPACE_MAX_LEN,
    )?;
    validate_max_len(
        ScheduledTaskField::TaskName,
        request.task_name,
        SCHEDULED_TASK_NAME_MAX_LEN,
    )?;
    validate_non_zero_ttl(request.claim_ttl)
}

fn validate_completion(completion: &ScheduledTaskCompletion) -> Result<()> {
    if completion.next_run_at <= completion.claim.scheduled_at {
        return Err(ScheduledTaskStoreError::invalid(
            ScheduledTaskField::NextRunAt,
            ScheduledTaskFieldProblem::NotAfterScheduledAt,
        ));
    }
    Ok(())
}

fn validate_renewal(renewal: &ScheduledTaskClaimRenewal<'_>) -> Result<()> {
    validate_non_empty(ScheduledTaskField::OwnerId, &renewal.claim.owner_id)?;
    validate_max_len(
        ScheduledTaskField::OwnerId,
        &renewal.claim.owner_id,
        SCHEDULED_TASK_OWNER_ID_MAX_LEN,
    )?;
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
