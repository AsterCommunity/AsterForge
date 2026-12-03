//! Database-backed runtime lease store (feature `store`).
//!
//! Runtime leases coordinate process-level singleton components across service instances. The
//! table `aster_forge_runtime_leases` belongs to this crate's domain ([`DOMAIN`]): it is
//! deliberately small and records the current owner of a lease key and the timestamp at which
//! another process may take over. Its entity is crate-private, its migration entries are
//! `crate::migrations()` (feature `migrations`), and products reach it only through
//! [`RuntimeLeaseDbStore`] and [`check_runtime_lease_fence`]. The store keeps the `Db` suffix
//! because [`RuntimeLeaseStore`] is the backend-neutral contract; this is its database
//! implementation. Product crates still decide which worker groups are singleton.
//!
//! Every acquisition increments the row's `generation`; renewal never does and release keeps it.
//! [`check_runtime_lease_fence`] locks the lease row inside a product transaction and rejects the
//! transaction when its [`RuntimeLeaseFence`] has been superseded, which is how destructive leased
//! tasks guard their writes against a stalled former leader.

use aster_forge_db::DbError;
use aster_forge_db::lock::LockingSelect;
use aster_forge_db::schema::{ForgeStore, ReverseDns, TableSpec, Verified};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, DatabaseConnection, DatabaseTransaction, EntityTrait,
    QueryFilter, Set, sea_query::Expr,
};

use crate::{
    RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseFence, RuntimeLeaseOwner, RuntimeLeaseStore,
};

pub(crate) mod entity;

use entity::{ActiveModel, Column, Entity, Model};

/// The runtime domain: the name of its migration set, the prefix of its migration entries
/// (`com.astercosm.forge.runtime/<entry>`) and [`RuntimeLeaseDbStore`]'s `ForgeStore::DOMAIN`.
pub const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.runtime");

/// Errors returned by [`RuntimeLeaseDbStore`].
#[derive(Debug, thiserror::Error)]
pub enum RuntimeLeaseStoreError {
    /// The lease's generation reached `i64::MAX`; acquiring it again would
    /// reissue a fence that older holders may still carry. An operator must
    /// retire the lease id (all its holders stopped) before it can be reused.
    #[error("runtime lease generation is exhausted")]
    GenerationExhausted,
    /// A database operation failed. The driver's text stays in the source, with Forge's
    /// classification ([`DbError::is_retryable`], [`DbError::database_error_kind`]).
    #[error("the runtime lease database operation failed")]
    Database(#[from] DbError),
}

/// SeaORM-backed implementation of [`RuntimeLeaseStore`] over `aster_forge_runtime_leases`.
///
/// Built once at startup with [`ForgeStore::connect`] from the `ForgeReady` that
/// `aster_forge_db_migration::run_product_migrations` (with `aster_forge_runtime::migrations()`
/// extended) or a `SchemaPreflight` requiring this store returns, then
/// cloned wherever a lease is supervised (clones share the pool). It never checks the schema
/// again and does not hand out its connection.
///
/// There is no other constructor, no connection accessor and no schema check method, and the
/// entity is not public:
///
/// ```compile_fail,E0599
/// fn build(db: sea_orm::DatabaseConnection) -> aster_forge_runtime::RuntimeLeaseDbStore {
///     aster_forge_runtime::RuntimeLeaseDbStore::new(db)
/// }
/// ```
///
/// ```compile_fail,E0599
/// fn raw(store: &aster_forge_runtime::RuntimeLeaseDbStore) -> &sea_orm::DatabaseConnection {
///     store.db()
/// }
/// ```
///
/// ```compile_fail,E0599
/// async fn check(store: &aster_forge_runtime::RuntimeLeaseDbStore) {
///     let _ = store.verify_schema().await;
/// }
/// ```
///
/// ```compile_fail,E0603
/// let _ = aster_forge_runtime::store::entity::Entity;
/// ```
///
/// ```compile_fail,E0425
/// let _ = aster_forge_runtime::Entity;
/// ```
///
/// ```compile_fail,E0412
/// fn row(_: aster_forge_runtime::Model) {}
/// ```
#[derive(Clone, Debug)]
pub struct RuntimeLeaseDbStore {
    db: DatabaseConnection,
}

impl ForgeStore for RuntimeLeaseDbStore {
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
impl RuntimeLeaseStore for RuntimeLeaseDbStore {
    type Error = RuntimeLeaseStoreError;

    async fn try_acquire(
        &self,
        claim: RuntimeLeaseClaim<'_>,
    ) -> std::result::Result<RuntimeLeaseAcquire, Self::Error> {
        try_insert_lease(&self.db, claim).await
    }

    async fn renew(
        &self,
        fence: &RuntimeLeaseFence,
        now: chrono::DateTime<chrono::Utc>,
        expires_at: chrono::DateTime<chrono::Utc>,
    ) -> std::result::Result<bool, Self::Error> {
        Ok(renew_lease(&self.db, fence, now, expires_at).await?)
    }

    async fn release(
        &self,
        fence: &RuntimeLeaseFence,
        now: chrono::DateTime<chrono::Utc>,
    ) -> std::result::Result<(), Self::Error> {
        Ok(release_lease(&self.db, fence, now).await?)
    }
}

async fn try_insert_lease(
    db: &DatabaseConnection,
    claim: RuntimeLeaseClaim<'_>,
) -> Result<RuntimeLeaseAcquire, RuntimeLeaseStoreError> {
    let insert_result = ActiveModel {
        lease_id: Set(claim.lease_id.to_string()),
        owner_id: Set(claim.owner_id.to_string()),
        expires_at: Set(claim.expires_at),
        last_renewed_at: Set(claim.now),
        created_at: Set(claim.now),
        updated_at: Set(claim.now),
        generation: Set(FIRST_GENERATION),
    }
    .insert(db)
    .await;

    match insert_result {
        Ok(_) => Ok(RuntimeLeaseAcquire::Acquired {
            generation: FIRST_GENERATION,
        }),
        Err(insert_error) => acquire_existing_lease(db, claim, insert_error).await,
    }
}

async fn acquire_existing_lease(
    db: &DatabaseConnection,
    claim: RuntimeLeaseClaim<'_>,
    insert_error: sea_orm::DbErr,
) -> Result<RuntimeLeaseAcquire, RuntimeLeaseStoreError> {
    let existing = Entity::find_by_id(claim.lease_id.to_string())
        .one(db)
        .await
        .map_err(DbError::from)?;
    let Some(existing) = existing else {
        return Err(DbError::from(insert_error).into());
    };

    if existing.owner_id != claim.owner_id && existing.expires_at > claim.now {
        return Ok(standby_from_model(existing));
    }

    // Compare-and-set on the generation that was read: a concurrent acquirer
    // that won first has already moved it, so this update matches no row.
    // Never hand out the same generation twice: at the end of the range the
    // lease is refused instead of reissuing the old fence.
    let Some(generation) = existing.generation.checked_add(1) else {
        return Err(RuntimeLeaseStoreError::GenerationExhausted);
    };
    let owner_or_expired = Condition::any()
        .add(Column::OwnerId.eq(claim.owner_id))
        .add(Column::ExpiresAt.lte(claim.now));
    let update = Entity::update_many()
        .col_expr(Column::OwnerId, Expr::value(claim.owner_id.to_string()))
        .col_expr(Column::ExpiresAt, Expr::value(claim.expires_at))
        .col_expr(Column::LastRenewedAt, Expr::value(claim.now))
        .col_expr(Column::UpdatedAt, Expr::value(claim.now))
        .col_expr(Column::Generation, Expr::value(generation))
        .filter(Column::LeaseId.eq(claim.lease_id))
        .filter(Column::Generation.eq(existing.generation))
        .filter(owner_or_expired)
        .exec(db)
        .await
        .map_err(DbError::from)?;

    if update.rows_affected == 1 {
        return Ok(RuntimeLeaseAcquire::Acquired { generation });
    }

    Ok(Entity::find_by_id(claim.lease_id.to_string())
        .one(db)
        .await
        .map_err(DbError::from)?
        .map_or(
            RuntimeLeaseAcquire::Standby { owner: None },
            standby_from_model,
        ))
}

async fn renew_lease(
    db: &DatabaseConnection,
    fence: &RuntimeLeaseFence,
    now: chrono::DateTime<chrono::Utc>,
    expires_at: chrono::DateTime<chrono::Utc>,
) -> aster_forge_db::Result<bool> {
    let update = Entity::update_many()
        .col_expr(Column::ExpiresAt, Expr::value(expires_at))
        .col_expr(Column::LastRenewedAt, Expr::value(now))
        .col_expr(Column::UpdatedAt, Expr::value(now))
        .filter(fence_condition(fence))
        // A renewal that reaches the database after the owner released the
        // lease must not revive it. A naturally expired lease that nobody has
        // taken over can still be renewed.
        .filter(Column::ExpiresAt.gt(released_expires_at()))
        .exec(db)
        .await
        .map_err(DbError::from)?;

    Ok(update.rows_affected == 1)
}

/// Marks the owned lease released instead of deleting it, so the generation
/// survives and the next acquisition still receives a higher one.
///
/// The released row expires at the Unix epoch: every claimant sees it as
/// expired whatever its own clock reads, and renewals refuse it.
async fn release_lease(
    db: &DatabaseConnection,
    fence: &RuntimeLeaseFence,
    now: chrono::DateTime<chrono::Utc>,
) -> aster_forge_db::Result<()> {
    Entity::update_many()
        .col_expr(Column::ExpiresAt, Expr::value(released_expires_at()))
        .col_expr(Column::UpdatedAt, Expr::value(now))
        .filter(fence_condition(fence))
        .exec(db)
        .await
        .map_err(DbError::from)?;

    Ok(())
}

fn fence_condition(fence: &RuntimeLeaseFence) -> Condition {
    Condition::all()
        .add(Column::LeaseId.eq(fence.lease_id.as_str()))
        .add(Column::OwnerId.eq(fence.owner_id.as_str()))
        .add(Column::Generation.eq(fence.generation))
}

/// Generation stored by the first acquisition of a lease row.
const FIRST_GENERATION: i64 = 1;

/// `expires_at` written by a cooperative release (the Unix epoch).
fn released_expires_at() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::UNIX_EPOCH
}

/// A fenced write was refused, or the fence could not be checked.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeLeaseFenceError {
    /// Another acquisition replaced the fence's generation (or the lease row is
    /// gone); the caller is no longer the leader and must not write.
    #[error("runtime lease fence superseded")]
    Superseded {
        /// Generation held by the caller.
        held: i64,
        /// Generation currently stored, if the row exists.
        current: Option<i64>,
    },
    /// The lease row could not be read or locked. The driver's text stays in the source, with
    /// Forge's classification.
    #[error("the runtime lease fence check could not read the lease row")]
    Database(#[from] DbError),
}

impl RuntimeLeaseFenceError {
    /// Whether the fence was superseded (as opposed to a database failure).
    #[must_use]
    pub const fn is_superseded(&self) -> bool {
        matches!(self, Self::Superseded { .. })
    }
}

/// Checks a lease fence inside a write transaction and holds the lease row
/// until that transaction ends.
///
/// Returns [`RuntimeLeaseFenceError::Superseded`] when the stored owner or
/// generation no longer matches `fence`; the caller should return the error so
/// the transaction rolls back without its side effects. On `PostgreSQL` and
/// `MySQL` the check takes `SELECT ... FOR UPDATE` on the lease row, so a
/// takeover (which updates that row) waits until this transaction ends: the
/// guarded writes either commit before the takeover or are rejected after it.
/// On `SQLite` the transaction is serialized by the single writer connection
/// within a process; a takeover from another process makes a later write in
/// this transaction fail with `SQLITE_BUSY` instead (see [`aster_forge_db::lock`]).
///
/// The lock also blocks this leader's own renewal, so keep guarded
/// transactions short. Expiry is deliberately not checked: an expired lease
/// that nobody has taken over yet is still safe to write under.
///
/// This is the one public function over `aster_forge_runtime_leases` that is not a store method.
/// It takes the product's transaction, and the transaction's database must be the one the
/// [`RuntimeLeaseDbStore`] was verified on. Whether it becomes a store method is open (#172 D10b).
///
/// # Errors
///
/// Returns [`RuntimeLeaseFenceError::Superseded`] for a stale fence and
/// [`RuntimeLeaseFenceError::Database`] when the lease row cannot be read.
pub async fn check_runtime_lease_fence(
    txn: &DatabaseTransaction,
    fence: &RuntimeLeaseFence,
) -> Result<(), RuntimeLeaseFenceError> {
    let current = Entity::find_by_id(fence.lease_id.clone())
        .one_for_update(txn)
        .await
        .map_err(DbError::from)?;
    match current {
        Some(row) if row.owner_id == fence.owner_id && row.generation == fence.generation => Ok(()),
        current => Err(RuntimeLeaseFenceError::Superseded {
            held: fence.generation,
            current: current.map(|row| row.generation),
        }),
    }
}

fn standby_from_model(model: Model) -> RuntimeLeaseAcquire {
    RuntimeLeaseAcquire::Standby {
        owner: Some(RuntimeLeaseOwner {
            owner_id: model.owner_id,
            expires_at: model.expires_at,
        }),
    }
}

#[cfg(all(test, feature = "migrations"))]
mod tests;
