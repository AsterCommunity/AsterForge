//! Database-backed runtime lease store (feature `store`).

use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_db::lock::{Locked, LockedOne, LockingSelect};
use aster_forge_db::schema::{ForgeStore, TableSpec, Verified};
use aster_forge_db::transaction::InTransaction;
use aster_forge_db::{DatabaseErrorKind, DbError};
use aster_forge_utils::id::{RuntimeId, RuntimeIdError};
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::TimestampProblem;
use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, Condition, DatabaseConnection, EntityTrait, QueryFilter, Set, UpdateMany,
    sea_query::Expr,
};

use super::supervisor::RuntimeLeaseStore;
use crate::{
    FencedWrite, RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseFence, RuntimeLeaseOwner,
    runtime_lease_expires_at,
};

pub(crate) mod entity;
#[cfg(feature = "test-support")]
mod test_support;
#[cfg(feature = "test-support")]
pub use test_support::RuntimeLeaseSnapshot;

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
    /// The store's clock reads a time no backend stores
    /// (a `Clock` reading). Nothing was written.
    #[error("the runtime lease store's clock reads an unstorable time")]
    Clock(#[source] TimestampProblem),
    /// The stored lease row's `owner_id` is not a runtime id. Only a row copied from the
    /// legacy `runtime_leases` table by `legacy::import().run()` can carry any other text;
    /// an acquisition still sees that lease as held and stands by without owner details, while
    /// [`RuntimeLeaseDbStore::current_holder`] reports this error until the row expires or is
    /// taken over.
    #[error("the stored runtime lease owner is not a runtime id")]
    StoredOwnerNotRuntimeId(#[source] RuntimeIdError),
    /// A database operation failed. The driver's text stays in the source, with Forge's
    /// classification ([`DbError::is_retryable`], [`DbError::database_error_kind`]).
    #[error("the runtime lease database operation failed")]
    Database(#[from] DbError),
}

/// The runtime lease store over `aster_forge_runtime_leases`.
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
/// ```compile_fail,E0425
/// let _ = aster_forge_runtime::Entity;
/// ```
///
/// ```compile_fail,E0425
/// fn row(_: aster_forge_runtime::Model) {}
/// ```
///
/// Runtime leases coordinate process-level singleton components across service instances. The
/// table `aster_forge_runtime_leases` belongs to this crate's domain ([`DOMAIN`]): it is
/// deliberately small and records the current owner of a lease key and the timestamp at which
/// another process may take over. Its entity is crate-private, its migration entries are
/// `crate::migrations()` (feature `migrations`), and products reach it only through
/// [`RuntimeLeaseDbStore`]: acquisition, renewal and release, and the methods only a database
/// can offer ([`RuntimeLeaseDbStore::check_fence_in`], which takes the product's transaction, and
/// [`RuntimeLeaseDbStore::current_holder`]). Product crates still
/// decide which worker groups are singleton.
///
/// Every acquisition increments the row's `generation`; renewal never does and release keeps it.
/// [`RuntimeLeaseDbStore::check_fence_in`] locks the lease row inside a product transaction and
/// rejects the transaction when its [`RuntimeLeaseFence`] has been superseded, which is how
/// destructive leased tasks guard their writes against a stalled former leader.
///
/// The store reads its clock (the one set on the `ForgeReady` it was connected from) once per
/// write, before its statements. Each statement autocommits and none takes a lock first, so no
/// lock witness precedes the reading: it is [`Clock::now_unlocked`] with
/// [`WaitBound::RowLocksOf`] a fenced transaction, the only thing that holds a lease row
/// ([`RuntimeLeaseDbStore::check_fence_in`]). A reading made stale by that wait only errs on the
/// safe side: a takeover treats the holder's lease as live for longer, and an acquisition or
/// renewal stores an earlier expiry than it could.
#[derive(Clone, Debug)]
pub struct RuntimeLeaseDbStore {
    db: DatabaseConnection,
    clock: Clock,
}

impl ForgeStore for RuntimeLeaseDbStore {
    const DOMAIN: ReverseDns = DOMAIN;
    type Config = ();

    fn tables() -> Vec<TableSpec> {
        vec![TableSpec::of::<Entity>()]
    }

    fn assemble(proof: Verified<Self>, (): ()) -> Self {
        let (db, clock) = proof.into_parts();
        Self { db, clock }
    }
}

impl RuntimeLeaseDbStore {
    /// Checks a lease fence inside a write transaction and holds the lease row
    /// until that transaction ends.
    ///
    /// Returns [`RuntimeLeaseFenceError::Superseded`] when the stored owner or
    /// generation no longer matches `fence`, or the row is missing; the caller
    /// should return the error so the transaction rolls back without its side
    /// effects. On `PostgreSQL` and `MySQL` the check takes
    /// `SELECT ... FOR UPDATE` on the lease row, so a takeover (which updates
    /// that row) waits until this transaction ends: the guarded writes either
    /// commit before the takeover or are rejected after it. On `SQLite` a Forge
    /// write transaction holds the database's writer lock from BEGIN (see
    /// [`aster_forge_db::lock`]), so a takeover, from this process or another,
    /// waits until this transaction ends just the same.
    ///
    /// The lock also blocks this leader's own renewal, so keep guarded
    /// transactions short. Expiry is deliberately not checked: an expired lease
    /// that nobody has taken over yet is still safe to write under, and the
    /// check does not depend on any host's clock.
    ///
    /// `txn` is the product's transaction (the method runs nothing on the
    /// store's own pool); its database must be the one this store was verified
    /// on.
    ///
    /// On success it returns the checked fence as the lock's witness
    /// ([`Locked`], #441), borrowed from `txn`: the one proof that the fence
    /// holds, and what a guarded write reads its clock with
    /// (`clock.now(&fenced)`), after the wait for the lease row. It covers the
    /// reading on every backend: on `PostgreSQL` and `MySQL` the row lock this
    /// check took, on `SQLite` the writer lock the transaction holds since
    /// BEGIN.
    ///
    /// ```ignore
    /// with_transaction(&db, async |txn| {
    ///     let fenced = lease_store.check_fence_in(txn, &fence).await?;
    ///     let now = clock.now(&fenced)?; // after the wait for the lease row
    ///     write_guarded_rows(txn, now).await
    /// })
    /// .await?;
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeLeaseFenceError::Superseded`] for a stale fence and
    /// [`RuntimeLeaseFenceError::Database`] when the lease row cannot be read.
    pub async fn check_fence_in<'t>(
        &self,
        txn: &'t impl InTransaction,
        fence: &RuntimeLeaseFence,
    ) -> Result<Locked<'t, RuntimeLeaseFence>, RuntimeLeaseFenceError> {
        let current = Entity::find_by_id(fence.lease_id.as_str().to_owned())
            .one_for_update(txn)
            .await
            .map_err(DbError::from)?;
        match current {
            LockedOne::Found(row)
                if row.owner_id == fence.owner_id.as_str()
                    && row.generation == fence.generation =>
            {
                Ok(row.map(|_| fence.clone()))
            }
            current @ (LockedOne::Found(_) | LockedOne::Absent) => {
                Err(RuntimeLeaseFenceError::Superseded {
                    held: fence.generation,
                    current: current.into_option().map(|row| row.generation),
                })
            }
        }
    }

    /// Who holds the lease `lease_id` now, by the store's clock (the one set on
    /// the `ForgeReady` it was connected from): its owner, the generation of
    /// that owner's acquisition and the stored expiry. It takes no `now`
    /// parameter by design: the store reads its own clock (#286), so callers
    /// pass no time.
    ///
    /// - `None` when no row exists (the lease was never acquired).
    /// - `None` when the lease has expired at the store's reading `now` (`expires_at <= now`,
    ///   compared at the stored microsecond precision), including a released
    ///   lease (its expiry is the Unix epoch): it is the same boundary at which another owner's acquisition
    ///   takes the lease over, so this returns `Some` exactly when
    ///   [`try_acquire`](Self::try_acquire) by another owner at the same reading would stay
    ///   standby, for a row whose stored owner is a runtime id. An expired lease that nobody has
    ///   taken over is not held, even though its owner's fence still passes
    ///   [`check_fence_in`](Self::check_fence_in) until a takeover.
    /// - Otherwise the stored holder ([`RuntimeLeaseOwner`]: lease, owner, generation and
    ///   expiry), or [`RuntimeLeaseStoreError::StoredOwnerNotRuntimeId`] when the live row's
    ///   stored `owner_id` is not a runtime id (a legacy-imported text owner; `try_acquire`
    ///   still stays standby on that row, with `owner: None`).
    ///
    /// This is a plain read on the store's pool: it takes no lock, does not
    /// wait for a guarded transaction that holds the lease row, and is not a
    /// fence. Its answer can be stale as soon as it returns (a takeover or
    /// release may land right after), so it serves discovery (which instance to
    /// route to) and never guards a write; guarded writes call
    /// [`check_fence_in`](Self::check_fence_in) with their own fence. The
    /// reading is taken first and waits for nothing (`WaitBound::NoLock`).
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeLeaseStoreError::Clock`] for an unstorable reading,
    /// [`RuntimeLeaseStoreError::StoredOwnerNotRuntimeId`] for an unexpired row whose stored
    /// `owner_id` is not a runtime id (a legacy-imported text owner), and
    /// [`RuntimeLeaseStoreError::Database`] when the row cannot be read.
    pub async fn current_holder(
        &self,
        lease_id: &ReverseDns,
    ) -> Result<Option<RuntimeLeaseOwner>, RuntimeLeaseStoreError> {
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(RuntimeLeaseStoreError::Clock)?;
        let row = Entity::find_by_id(lease_id.as_str().to_owned())
            .one(&self.db)
            .await
            .map_err(DbError::from)?;
        row.filter(|row| row.expires_at > now)
            .map(|row| owner_from_model(lease_id, &row))
            .transpose()
    }
}

impl RuntimeLeaseDbStore {
    /// The reading a lease write is dated with, taken before its statement (see the
    /// [module documentation](self)).
    fn write_reading(&self) -> Result<DateTime<Utc>, RuntimeLeaseStoreError> {
        self.clock
            .now_unlocked(WaitBound::RowLocksOf(
                "a transaction that checked this lease's fence (check_fence_in)",
            ))
            .map_err(RuntimeLeaseStoreError::Clock)
    }
}

/// Acquisition, renewal and release: what the supervisor
/// ([`run_runtime_lease_supervisor`](crate::run_runtime_lease_supervisor)) drives, and what a
/// product that holds a lease of its own (a remote tunnel's owner) calls directly.
impl RuntimeLeaseDbStore {
    /// Attempts to acquire the lease for the caller.
    ///
    /// Another owner's lease is taken over only once it has expired at the store's reading `now`
    /// (`expires_at <= now`); an acquisition stores [`runtime_lease_expires_at`]`(now,
    /// claim.ttl)`. A zero `ttl` stores `now`, so the acquired lease is already expired and
    /// another owner can take it over at the same reading: direct callers pass a positive TTL
    /// (the supervisor substitutes [`DEFAULT_RUNTIME_LEASE_TTL`](crate::DEFAULT_RUNTIME_LEASE_TTL)
    /// for a zero TTL). Every successful acquisition stores and returns its
    /// [`RuntimeLeaseOwner`] (this lease, the claiming owner, a generation strictly greater than
    /// the previous one for this lease, and the stored expiry), including when the same owner
    /// reacquires, and generations survive release.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeLeaseStoreError`] when the clock reading or the database fails.
    pub async fn try_acquire(
        &self,
        claim: RuntimeLeaseClaim<'_>,
    ) -> std::result::Result<RuntimeLeaseAcquire, RuntimeLeaseStoreError> {
        acquire_lease(&self.db, claim, self.write_reading()?).await
    }

    /// Renews an owned lease to expire at [`runtime_lease_expires_at`]`(now, ttl)` for the
    /// store's reading `now`: [`FencedWrite::Applied`] while ownership was still held,
    /// [`FencedWrite::Fenced`] once it is lost. Matches lease id, owner id and generation, and
    /// never changes the generation. A zero `ttl` stores `now` and still answers
    /// `FencedWrite::Applied` while ownership was held, so the lease is immediately
    /// acquirable: direct callers pass a positive TTL (the supervisor substitutes
    /// [`DEFAULT_RUNTIME_LEASE_TTL`](crate::DEFAULT_RUNTIME_LEASE_TTL) for a zero TTL).
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeLeaseStoreError`] when the clock reading or the database fails.
    pub async fn renew(
        &self,
        fence: &RuntimeLeaseFence,
        ttl: std::time::Duration,
    ) -> std::result::Result<FencedWrite, RuntimeLeaseStoreError> {
        let now = self.write_reading()?;
        Ok(renew_lease(&self.db, fence, now, runtime_lease_expires_at(now, ttl)).await?)
    }

    /// Releases an owned lease during cooperative shutdown: the lease is acquirable at once and
    /// keeps its generation. Once a release for a fence has succeeded, every later
    /// [`Self::renew`] with that fence returns `Ok(FencedWrite::Fenced)`, including a renewal sent before the
    /// release that reaches the store after it.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeLeaseStoreError`] when the clock reading or the database fails.
    pub async fn release(
        &self,
        fence: &RuntimeLeaseFence,
    ) -> std::result::Result<(), RuntimeLeaseStoreError> {
        Ok(release_lease(&self.db, fence, self.write_reading()?).await?)
    }
}

#[async_trait::async_trait]
impl RuntimeLeaseStore for RuntimeLeaseDbStore {
    type Error = RuntimeLeaseStoreError;

    async fn try_acquire(
        &self,
        claim: RuntimeLeaseClaim<'_>,
    ) -> std::result::Result<RuntimeLeaseAcquire, Self::Error> {
        Self::try_acquire(self, claim).await
    }

    async fn renew(
        &self,
        fence: &RuntimeLeaseFence,
        ttl: std::time::Duration,
    ) -> std::result::Result<FencedWrite, Self::Error> {
        Self::renew(self, fence, ttl).await
    }

    async fn release(&self, fence: &RuntimeLeaseFence) -> std::result::Result<(), Self::Error> {
        Self::release(self, fence).await
    }
}

/// Reads the lease row, then takes it over (or stands by) when it exists and inserts it when it
/// does not.
///
/// The read comes first (#449), as a plain read: a standby retries every few seconds, and an
/// `INSERT` that finds the row fails, which `PostgreSQL` logs as an error, while `MySQL` makes it
/// (like a conditional `UPDATE`) wait for a guarded transaction that holds the row. Only a
/// takeover, which must wait for that transaction, writes.
///
/// Nothing after the insert touches the database (#211). `ActiveModel::insert` would read the row
/// back on backends without `RETURNING` (`MySQL`, and `SQLite` unless sea-orm's
/// `sqlite-use-returning-for-3_35` happens to be unified in), and a failure of that read reported
/// a held lease as failed or skipped a fence value. Only a duplicate key means another claimant
/// inserted the row after this one's read: any other insert error is returned as it is (an insert
/// that failed wrote nothing; a lost response leaves the outcome unknown, and the owner's next
/// attempt reacquires its own row under a higher generation).
///
/// `now` is the store's reading, already at the stored precision.
async fn acquire_lease(
    db: &DatabaseConnection,
    claim: RuntimeLeaseClaim<'_>,
    now: DateTime<Utc>,
) -> Result<RuntimeLeaseAcquire, RuntimeLeaseStoreError> {
    let expires_at = runtime_lease_expires_at(now, claim.ttl);
    if let Some(existing) = find_lease(db, claim.lease_id.as_str()).await? {
        return acquire_existing_lease(
            db,
            existing,
            claim.lease_id,
            claim.owner_id,
            now,
            expires_at,
        )
        .await;
    }
    // Test hook: no row was read, and the insert has not run.
    aster_forge_db::pause_point!("runtime_lease_acquire.before_insert");
    let inserted = Entity::insert(ActiveModel {
        lease_id: Set(claim.lease_id.as_str().to_owned()),
        owner_id: Set(claim.owner_id.as_str().to_owned()),
        expires_at: Set(expires_at),
        last_renewed_at: Set(now),
        created_at: Set(now),
        updated_at: Set(now),
        generation: Set(FIRST_GENERATION),
    })
    .exec_without_returning(db)
    .await
    .map_err(DbError::from);

    match inserted {
        Ok(_) => {
            // Test hook: the row is written (autocommitted). Nothing after this point may touch
            // the database, or its failure would report a held lease as failed.
            aster_forge_db::pause_point!("runtime_lease_acquire.after_insert");
            aster_forge_logging::trace!(
                outcome = "inserted",
                generation = FIRST_GENERATION,
                "runtime lease row inserted"
            );
            Ok(RuntimeLeaseAcquire::Acquired {
                owner: RuntimeLeaseOwner {
                    lease_id: claim.lease_id.clone(),
                    owner_id: claim.owner_id.clone(),
                    generation: FIRST_GENERATION,
                    expires_at,
                },
            })
        }
        Err(error) if error.database_error_kind() == Some(DatabaseErrorKind::UniqueConstraint) => {
            // Rows are never deleted (release keeps them), so a duplicate key with no row means
            // the table was changed outside the store: report the insert's error.
            match find_lease(db, claim.lease_id.as_str()).await? {
                Some(existing) => {
                    acquire_existing_lease(
                        db,
                        existing,
                        claim.lease_id,
                        claim.owner_id,
                        now,
                        expires_at,
                    )
                    .await
                }
                None => Err(error.into()),
            }
        }
        Err(error) => Err(error.into()),
    }
}

async fn find_lease(
    db: &DatabaseConnection,
    lease_id: &str,
) -> aster_forge_db::Result<Option<Model>> {
    Entity::find_by_id(lease_id.to_owned())
        .one(db)
        .await
        .map_err(DbError::from)
}

/// Takes over (or reacquires) a lease whose row was read as `existing`. `now` and `expires_at` are
/// already at the stored precision.
async fn acquire_existing_lease(
    db: &DatabaseConnection,
    existing: Model,
    lease_id: &ReverseDns,
    owner_id: &RuntimeId,
    now: DateTime<Utc>,
    expires_at: DateTime<Utc>,
) -> Result<RuntimeLeaseAcquire, RuntimeLeaseStoreError> {
    // Test hook: the row is read, the compare-and-set below has not run.
    aster_forge_db::pause_point!("runtime_lease_acquire.after_read");

    let reacquire = existing.owner_id == owner_id.as_str();
    if !reacquire && existing.expires_at > now {
        aster_forge_logging::trace!(
            outcome = "held",
            generation = existing.generation,
            "runtime lease row held by another owner"
        );
        return Ok(standby_from_model(lease_id, &existing));
    }

    // Compare-and-set on the generation that was read: a concurrent acquirer
    // that won first has already moved it, so this update matches no row.
    // Never hand out the same generation twice: at the end of the range the
    // lease is refused instead of reissuing the old fence.
    let Some(generation) = existing.generation.checked_add(1) else {
        return Err(RuntimeLeaseStoreError::GenerationExhausted);
    };
    let owner_or_expired = Condition::any()
        .add(Column::OwnerId.eq(owner_id.as_str()))
        .add(Column::ExpiresAt.lte(now));
    let fence = Condition::all()
        .add(Column::Generation.eq(existing.generation))
        .add(owner_or_expired);
    let updated = update_row(db, &existing.lease_id, fence, |update| {
        update
            .col_expr(Column::OwnerId, Expr::value(owner_id.as_str()))
            .col_expr(Column::ExpiresAt, Expr::value(expires_at))
            .col_expr(Column::LastRenewedAt, Expr::value(now))
            .col_expr(Column::UpdatedAt, Expr::value(now))
            .col_expr(Column::Generation, Expr::value(generation))
    })
    .await?;

    if updated == 1 {
        aster_forge_logging::trace!(
            outcome = if reacquire {
                "reacquired"
            } else {
                "taken_over"
            },
            generation,
            "runtime lease row updated"
        );
        return Ok(RuntimeLeaseAcquire::Acquired {
            owner: RuntimeLeaseOwner {
                lease_id: lease_id.clone(),
                owner_id: owner_id.clone(),
                generation,
                expires_at,
            },
        });
    }
    aster_forge_logging::trace!(
        outcome = "lost_race",
        generation = existing.generation,
        "runtime lease row moved before the update"
    );

    Ok(find_lease(db, &existing.lease_id)
        .await?
        .map_or(RuntimeLeaseAcquire::Standby { owner: None }, |model| {
            standby_from_model(lease_id, &model)
        }))
}

async fn renew_lease(
    db: &DatabaseConnection,
    fence: &RuntimeLeaseFence,
    now: DateTime<Utc>,
    expires_at: DateTime<Utc>,
) -> aster_forge_db::Result<FencedWrite> {
    // A renewal that reaches the database after the owner released the lease must not revive
    // it. A naturally expired lease that nobody has taken over can still be renewed.
    let held = fence_condition(fence).add(Column::ExpiresAt.gt(released_expires_at()));
    let updated = update_row(db, fence.lease_id.as_str(), held, |update| {
        update
            .col_expr(Column::ExpiresAt, Expr::value(expires_at))
            .col_expr(Column::LastRenewedAt, Expr::value(now))
            .col_expr(Column::UpdatedAt, Expr::value(now))
    })
    .await?;

    Ok(if updated == 1 {
        FencedWrite::Applied
    } else {
        FencedWrite::Fenced
    })
}

/// Marks the owned lease released instead of deleting it, so the generation
/// survives and the next acquisition still receives a higher one.
///
/// The released row expires at the Unix epoch: every claimant sees it as
/// expired whatever its own clock reads, and renewals refuse it.
async fn release_lease(
    db: &DatabaseConnection,
    fence: &RuntimeLeaseFence,
    now: DateTime<Utc>,
) -> aster_forge_db::Result<()> {
    update_row(
        db,
        fence.lease_id.as_str(),
        fence_condition(fence),
        |update| {
            update
                .col_expr(Column::ExpiresAt, Expr::value(released_expires_at()))
                .col_expr(Column::UpdatedAt, Expr::value(now))
        },
    )
    .await?;

    Ok(())
}

/// The fence of the lease row's writes: still this owner's, at this generation.
fn fence_condition(fence: &RuntimeLeaseFence) -> Condition {
    Condition::all()
        .add(Column::OwnerId.eq(fence.owner_id.as_str()))
        .add(Column::Generation.eq(fence.generation))
}

/// Writes the lease row `lease_id`, if it still matches `fence`, with what `set` adds, and returns
/// how many rows it wrote (0 or 1). The one-row exemption of #543: one statement by the full
/// primary key, run on its own on the pool (it takes the connection, never a caller's
/// transaction), so it locks that row and nothing else, and there is no lock order to keep.
async fn update_row(
    db: &DatabaseConnection,
    lease_id: &str,
    fence: Condition,
    set: impl FnOnce(UpdateMany<Entity>) -> UpdateMany<Entity>,
) -> aster_forge_db::Result<u64> {
    #[expect(
        clippy::disallowed_methods,
        reason = "#543 one-row exemption: one statement by the full primary key, on its own connection"
    )]
    let update = Entity::update_many();
    let result = set(update)
        .filter(Column::LeaseId.eq(lease_id))
        .filter(fence)
        .exec(db)
        .await
        .map_err(DbError::from)?;
    Ok(result.rows_affected)
}

/// Generation stored by the first acquisition of a lease row.
const FIRST_GENERATION: i64 = 1;

/// `expires_at` written by a cooperative release (the Unix epoch).
fn released_expires_at() -> DateTime<Utc> {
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

fn standby_from_model(lease_id: &ReverseDns, model: &Model) -> RuntimeLeaseAcquire {
    RuntimeLeaseAcquire::Standby {
        owner: owner_from_model(lease_id, model).ok(),
    }
}

fn owner_from_model(
    lease_id: &ReverseDns,
    model: &Model,
) -> Result<RuntimeLeaseOwner, RuntimeLeaseStoreError> {
    Ok(RuntimeLeaseOwner {
        lease_id: lease_id.clone(),
        owner_id: RuntimeId::parse(&model.owner_id)
            .map_err(RuntimeLeaseStoreError::StoredOwnerNotRuntimeId)?,
        generation: model.generation,
        expires_at: model.expires_at,
    })
}

#[cfg(all(test, feature = "migrations"))]
mod tests;
