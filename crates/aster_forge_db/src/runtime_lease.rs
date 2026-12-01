//! Database-backed runtime lease store.
//!
//! Runtime leases coordinate process-level singleton components across service
//! instances. The table is deliberately small and infrastructure-owned: it
//! records the current owner of a lease key and the timestamp at which another
//! process may take over. Product crates still decide which worker groups are
//! singleton and run their own migrations; this module provides the shared
//! entity, store implementation, and stable table/column names.
//!
//! Every acquisition increments the row's `generation`; renewal never does and
//! release keeps it. [`check_runtime_lease_fence`] locks the lease row inside
//! a product transaction and rejects the transaction when its
//! [`RuntimeLeaseFence`] has been superseded, which is how destructive leased
//! tasks guard their writes against a stalled former leader.

use aster_forge_runtime::{
    RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseFence, RuntimeLeaseOwner, RuntimeLeaseStore,
};
use sea_orm::entity::prelude::*;
use sea_orm::sea_query::{
    Alias, ColumnDef, Table, TableAlterStatement, TableCreateStatement, TableDropStatement,
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, DatabaseBackend, DatabaseConnection,
    DatabaseTransaction, EntityTrait, QueryFilter, Set, sea_query::Expr,
};

use crate::DbError;
use crate::lock::LockingSelect;

/// Runtime lease table name.
pub const RUNTIME_LEASES_TABLE: &str = "runtime_leases";
/// Runtime lease identifier column name.
pub const RUNTIME_LEASE_ID_COLUMN: &str = "lease_id";
/// Runtime lease owner column name.
pub const RUNTIME_LEASE_OWNER_ID_COLUMN: &str = "owner_id";
/// Runtime lease expiry column name.
pub const RUNTIME_LEASE_EXPIRES_AT_COLUMN: &str = "expires_at";
/// Runtime lease last-renewed column name.
pub const RUNTIME_LEASE_LAST_RENEWED_AT_COLUMN: &str = "last_renewed_at";
/// Runtime lease created-at column name.
pub const RUNTIME_LEASE_CREATED_AT_COLUMN: &str = "created_at";
/// Runtime lease updated-at column name.
pub const RUNTIME_LEASE_UPDATED_AT_COLUMN: &str = "updated_at";
/// Runtime lease generation (fencing token) column name.
pub const RUNTIME_LEASE_GENERATION_COLUMN: &str = "generation";

/// Builds the shared `runtime_leases` table creation statement.
///
/// Product migration crates should call this helper instead of duplicating the
/// table shape. Forge owns this table contract because [`RuntimeLeaseDbStore`]
/// owns its row semantics and update rules.
#[must_use]
pub fn create_runtime_leases_table(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(runtime_leases_table())
        .if_not_exists()
        .col(
            ColumnDef::new(runtime_lease_id())
                .string_len(191)
                .not_null()
                .primary_key(),
        )
        .col(
            ColumnDef::new(runtime_lease_owner_id())
                .string_len(191)
                .not_null(),
        )
        .col(utc_datetime_column(backend, runtime_lease_expires_at()).not_null())
        .col(utc_datetime_column(backend, runtime_lease_last_renewed_at()).not_null())
        .col(utc_datetime_column(backend, runtime_lease_created_at()).not_null())
        .col(utc_datetime_column(backend, runtime_lease_updated_at()).not_null())
        .to_owned()
}

/// Adds the `generation` fencing column to an existing `runtime_leases` table.
///
/// Call it from a new product migration that runs after the one calling
/// [`create_runtime_leases_table`], which keeps its original shape so that
/// shipped migrations stay unchanged. The column is a 64-bit `NOT NULL
/// DEFAULT 0` integer (`bigint` on `PostgreSQL` and `MySQL`, `integer` on
/// `SQLite`); existing rows start at 0 and the
/// first acquisition after the upgrade moves them to 1.
#[must_use]
pub fn add_runtime_lease_generation_column() -> TableAlterStatement {
    Table::alter()
        .table(runtime_leases_table())
        .add_column(
            ColumnDef::new(Alias::new(RUNTIME_LEASE_GENERATION_COLUMN))
                .big_integer()
                .not_null()
                .default(0),
        )
        .to_owned()
}

/// Drops the `generation` column; the `down` counterpart of
/// [`add_runtime_lease_generation_column`].
#[must_use]
pub fn drop_runtime_lease_generation_column() -> TableAlterStatement {
    Table::alter()
        .table(runtime_leases_table())
        .drop_column(Alias::new(RUNTIME_LEASE_GENERATION_COLUMN))
        .to_owned()
}

/// Builds the shared `runtime_leases` table drop statement.
#[must_use]
pub fn drop_runtime_leases_table() -> TableDropStatement {
    Table::drop()
        .table(runtime_leases_table())
        .if_exists()
        .to_owned()
}

fn runtime_leases_table() -> Alias {
    Alias::new(RUNTIME_LEASES_TABLE)
}

fn runtime_lease_id() -> Alias {
    Alias::new(RUNTIME_LEASE_ID_COLUMN)
}

fn runtime_lease_owner_id() -> Alias {
    Alias::new(RUNTIME_LEASE_OWNER_ID_COLUMN)
}

fn runtime_lease_expires_at() -> Alias {
    Alias::new(RUNTIME_LEASE_EXPIRES_AT_COLUMN)
}

fn runtime_lease_last_renewed_at() -> Alias {
    Alias::new(RUNTIME_LEASE_LAST_RENEWED_AT_COLUMN)
}

fn runtime_lease_created_at() -> Alias {
    Alias::new(RUNTIME_LEASE_CREATED_AT_COLUMN)
}

fn runtime_lease_updated_at() -> Alias {
    Alias::new(RUNTIME_LEASE_UPDATED_AT_COLUMN)
}

fn utc_datetime_column(backend: DatabaseBackend, column: Alias) -> ColumnDef {
    let mut definition = ColumnDef::new(column);
    match backend {
        DatabaseBackend::MySql => {
            definition.custom(Alias::new("datetime(6)"));
        }
        _ => {
            definition.timestamp_with_time_zone();
        }
    }
    definition
}

/// `SeaORM` model for `runtime_leases`.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "runtime_leases")]
pub struct Model {
    /// Stable lease key shared by all service instances.
    #[sea_orm(primary_key, auto_increment = false)]
    pub lease_id: String,
    /// Owner identifier stored by the active process.
    pub owner_id: String,
    /// Timestamp after which another owner may take over.
    pub expires_at: DateTimeUtc,
    /// Timestamp of the last successful acquisition or renewal.
    pub last_renewed_at: DateTimeUtc,
    /// Row creation timestamp.
    pub created_at: DateTimeUtc,
    /// Row update timestamp.
    pub updated_at: DateTimeUtc,
    /// Fencing token: incremented on every acquisition, never on renewal or release.
    pub generation: i64,
}

/// `SeaORM` relation marker; the entity defines no relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}

/// SeaORM-backed implementation of [`RuntimeLeaseStore`].
#[derive(Clone)]
pub struct RuntimeLeaseDbStore {
    db: DatabaseConnection,
}

impl RuntimeLeaseDbStore {
    /// Creates a runtime lease store from a `SeaORM` database connection.
    #[must_use]
    pub const fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    /// Returns the underlying database connection.
    #[must_use]
    pub const fn db(&self) -> &DatabaseConnection {
        &self.db
    }
}

#[async_trait::async_trait]
impl RuntimeLeaseStore for RuntimeLeaseDbStore {
    type Error = DbError;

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
        renew_lease(&self.db, fence, now, expires_at).await
    }

    async fn release(
        &self,
        fence: &RuntimeLeaseFence,
        now: chrono::DateTime<chrono::Utc>,
    ) -> std::result::Result<(), Self::Error> {
        release_lease(&self.db, fence, now).await
    }
}

async fn try_insert_lease(
    db: &DatabaseConnection,
    claim: RuntimeLeaseClaim<'_>,
) -> crate::Result<RuntimeLeaseAcquire> {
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
) -> crate::Result<RuntimeLeaseAcquire> {
    let existing = Entity::find_by_id(claim.lease_id.to_string())
        .one(db)
        .await
        .map_err(DbError::from)?;
    let Some(existing) = existing else {
        return Err(DbError::from(insert_error));
    };

    if existing.owner_id != claim.owner_id && existing.expires_at > claim.now {
        return Ok(standby_from_model(existing));
    }

    // Compare-and-set on the generation that was read: a concurrent acquirer
    // that won first has already moved it, so this update matches no row.
    let generation = existing.generation.saturating_add(1);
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

    Entity::find_by_id(claim.lease_id.to_string())
        .one(db)
        .await
        .map_err(DbError::from)?
        .map_or(Ok(RuntimeLeaseAcquire::Standby { owner: None }), |model| {
            Ok(standby_from_model(model))
        })
}

async fn renew_lease(
    db: &DatabaseConnection,
    fence: &RuntimeLeaseFence,
    now: chrono::DateTime<chrono::Utc>,
    expires_at: chrono::DateTime<chrono::Utc>,
) -> crate::Result<bool> {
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
) -> crate::Result<()> {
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
    /// The lease row could not be read or locked.
    #[error(transparent)]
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
/// this transaction fail with `SQLITE_BUSY` instead (see [`crate::lock`]).
///
/// The lock also blocks this leader's own renewal, so keep guarded
/// transactions short. Expiry is deliberately not checked: an expired lease
/// that nobody has taken over yet is still safe to write under.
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

#[cfg(test)]
mod tests {
    use aster_forge_runtime::{
        RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseFence, RuntimeLeaseStore,
    };
    use chrono::{DateTime, Utc};
    use sea_orm::sea_query::{MysqlQueryBuilder, PostgresQueryBuilder, SqliteQueryBuilder};
    use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseBackend, EntityTrait};

    use super::{
        Entity, RuntimeLeaseDbStore, RuntimeLeaseFenceError, add_runtime_lease_generation_column,
        check_runtime_lease_fence, create_runtime_leases_table,
        drop_runtime_lease_generation_column,
    };
    use crate::transaction::with_transaction;

    const LEASE: &str = "aster.test";

    fn single_connection_memory() -> ConnectOptions {
        let mut options = ConnectOptions::new("sqlite::memory:");
        options.max_connections(1);
        options
    }

    /// Builds the table exactly like a product migration list would: the
    /// shipped create builder, then the generation column migration.
    async fn sqlite_store() -> RuntimeLeaseDbStore {
        // One connection, so every handle sees the same in-memory database.
        let db = Database::connect(single_connection_memory())
            .await
            .expect("sqlite memory database should connect");
        let backend = db.get_database_backend();
        db.execute(&create_runtime_leases_table(backend))
            .await
            .expect("runtime leases table should be created");
        db.execute(&add_runtime_lease_generation_column())
            .await
            .expect("generation column should be added");
        db.execute_unprepared("CREATE TABLE guarded_writes (id INTEGER PRIMARY KEY)")
            .await
            .expect("guarded write table should be created");
        RuntimeLeaseDbStore::new(db)
    }

    fn claim(owner_id: &str, now: DateTime<Utc>, ttl_secs: i64) -> RuntimeLeaseClaim<'_> {
        RuntimeLeaseClaim {
            lease_id: LEASE,
            owner_id,
            now,
            expires_at: now + chrono::Duration::seconds(ttl_secs),
        }
    }

    fn fence(owner_id: &str, generation: i64) -> RuntimeLeaseFence {
        RuntimeLeaseFence {
            lease_id: LEASE.to_string(),
            owner_id: owner_id.to_string(),
            generation,
        }
    }

    async fn acquire(
        store: &RuntimeLeaseDbStore,
        owner_id: &str,
        now: DateTime<Utc>,
        ttl_secs: i64,
    ) -> RuntimeLeaseAcquire {
        store
            .try_acquire(claim(owner_id, now, ttl_secs))
            .await
            .expect("acquire should query")
    }

    async fn stored_generation(store: &RuntimeLeaseDbStore) -> i64 {
        Entity::find_by_id(LEASE.to_string())
            .one(store.db())
            .await
            .expect("lease row should load")
            .expect("lease row should exist")
            .generation
    }

    /// Runs one guarded write: fence check, then an insert, in one transaction.
    async fn guarded_write(
        store: &RuntimeLeaseDbStore,
        fence: &RuntimeLeaseFence,
        id: i64,
    ) -> Result<(), RuntimeLeaseFenceError> {
        with_transaction(store.db(), async |txn| {
            check_runtime_lease_fence(txn, fence).await?;
            txn.execute_unprepared(&format!("INSERT INTO guarded_writes (id) VALUES ({id})"))
                .await
                .map_err(crate::DbError::from)?;
            Ok::<_, RuntimeLeaseFenceError>(())
        })
        .await
    }

    async fn guarded_rows(store: &RuntimeLeaseDbStore) -> Vec<i64> {
        store
            .db()
            .query_all_raw(sea_orm::Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT id FROM guarded_writes ORDER BY id",
            ))
            .await
            .expect("guarded rows should load")
            .iter()
            .map(|row| row.try_get_by_index::<i64>(0).expect("id column"))
            .collect()
    }

    fn create_table_sql(backend: DatabaseBackend) -> String {
        let table = create_runtime_leases_table(backend);
        match backend {
            DatabaseBackend::MySql => table.to_string(MysqlQueryBuilder),
            DatabaseBackend::Postgres => table.to_string(PostgresQueryBuilder),
            DatabaseBackend::Sqlite => table.to_string(SqliteQueryBuilder),
            _ => unreachable!("unsupported backend in runtime lease table test"),
        }
    }

    #[test]
    fn create_runtime_leases_table_uses_stable_shape() {
        let sqlite_sql = create_table_sql(DatabaseBackend::Sqlite);
        assert!(sqlite_sql.contains("CREATE TABLE IF NOT EXISTS \"runtime_leases\""));
        assert!(sqlite_sql.contains("\"lease_id\" varchar(191) NOT NULL PRIMARY KEY"));
        assert!(sqlite_sql.contains("\"owner_id\" varchar(191) NOT NULL"));
        assert!(sqlite_sql.contains("\"expires_at\" timestamp_with_timezone_text NOT NULL"));
        // Shipped product migrations call this builder: it must not grow columns.
        assert!(!sqlite_sql.contains("generation"));

        let mysql_sql = create_table_sql(DatabaseBackend::MySql);
        assert!(mysql_sql.contains("`expires_at` datetime(6) NOT NULL"));

        let postgres_sql = create_table_sql(DatabaseBackend::Postgres);
        assert!(postgres_sql.contains("\"expires_at\" timestamp with time zone NOT NULL"));
    }

    #[test]
    fn generation_column_migration_is_portable() {
        let add = add_runtime_lease_generation_column();
        // SQLite's INTEGER affinity is 64-bit.
        assert_eq!(
            add.to_string(SqliteQueryBuilder),
            "ALTER TABLE \"runtime_leases\" ADD COLUMN \"generation\" integer NOT NULL DEFAULT 0"
        );
        assert_eq!(
            add.to_string(PostgresQueryBuilder),
            "ALTER TABLE \"runtime_leases\" ADD COLUMN \"generation\" bigint NOT NULL DEFAULT 0"
        );
        assert_eq!(
            add.to_string(MysqlQueryBuilder),
            "ALTER TABLE `runtime_leases` ADD COLUMN `generation` bigint NOT NULL DEFAULT 0"
        );
        assert_eq!(
            drop_runtime_lease_generation_column().to_string(PostgresQueryBuilder),
            "ALTER TABLE \"runtime_leases\" DROP COLUMN \"generation\""
        );
    }

    #[tokio::test]
    async fn rows_created_before_the_migration_start_at_zero_and_move_to_one() {
        let db = Database::connect(single_connection_memory())
            .await
            .expect("sqlite memory database should connect");
        db.execute(&create_runtime_leases_table(DatabaseBackend::Sqlite))
            .await
            .expect("table");
        db.execute_unprepared(
            "INSERT INTO runtime_leases (lease_id, owner_id, expires_at, last_renewed_at, \
             created_at, updated_at) VALUES ('aster.test', 'old-binary', \
             '2000-01-01T00:00:00+00:00', '2000-01-01T00:00:00+00:00', \
             '2000-01-01T00:00:00+00:00', '2000-01-01T00:00:00+00:00')",
        )
        .await
        .expect("legacy row");
        db.execute(&add_runtime_lease_generation_column())
            .await
            .expect("migration");
        let store = RuntimeLeaseDbStore::new(db);
        assert_eq!(stored_generation(&store).await, 0);
        assert_eq!(
            acquire(&store, "node-a", Utc::now(), 30).await,
            RuntimeLeaseAcquire::Acquired { generation: 1 }
        );
        store
            .db()
            .execute(&drop_runtime_lease_generation_column())
            .await
            .expect("down migration should drop the column on SQLite");
    }

    #[tokio::test]
    async fn acquiring_new_lease_inserts_owner_at_generation_one() {
        let store = sqlite_store().await;
        assert_eq!(
            acquire(&store, "node-a", Utc::now(), 30).await,
            RuntimeLeaseAcquire::Acquired { generation: 1 }
        );
        assert_eq!(stored_generation(&store).await, 1);
    }

    #[tokio::test]
    async fn held_unexpired_lease_returns_standby_owner_without_moving_the_generation() {
        let store = sqlite_store().await;
        let now = Utc::now();
        acquire(&store, "node-a", now, 30).await;

        match acquire(&store, "node-b", now, 30).await {
            RuntimeLeaseAcquire::Standby { owner: Some(owner) } => {
                assert_eq!(owner.owner_id, "node-a");
            }
            other => panic!("expected standby owner, got {other:?}"),
        }
        assert_eq!(stored_generation(&store).await, 1);
    }

    #[tokio::test]
    async fn expiry_is_the_exact_takeover_boundary() {
        let store = sqlite_store().await;
        let now = Utc::now();
        acquire(&store, "node-a", now, 10).await;
        let expiry = now + chrono::Duration::seconds(10);

        assert!(matches!(
            acquire(
                &store,
                "node-b",
                expiry - chrono::Duration::microseconds(1),
                30
            )
            .await,
            RuntimeLeaseAcquire::Standby { .. }
        ));
        assert_eq!(
            acquire(&store, "node-b", expiry, 30).await,
            RuntimeLeaseAcquire::Acquired { generation: 2 }
        );
    }

    #[tokio::test]
    async fn every_takeover_increments_the_generation_and_renewal_never_does() {
        let store = sqlite_store().await;
        let now = Utc::now();
        assert_eq!(
            acquire(&store, "node-a", now, 1).await,
            RuntimeLeaseAcquire::Acquired { generation: 1 }
        );
        for second in 0..3 {
            let at = now + chrono::Duration::milliseconds(200 * (second + 1));
            assert!(
                store
                    .renew(&fence("node-a", 1), at, at + chrono::Duration::seconds(1))
                    .await
                    .expect("renew should query")
            );
            assert_eq!(stored_generation(&store).await, 1);
        }

        let later = now + chrono::Duration::seconds(5);
        assert_eq!(
            acquire(&store, "node-b", later, 1).await,
            RuntimeLeaseAcquire::Acquired { generation: 2 }
        );
        let later = later + chrono::Duration::seconds(5);
        assert_eq!(
            acquire(&store, "node-a", later, 1).await,
            RuntimeLeaseAcquire::Acquired { generation: 3 }
        );
        // The same owner reacquiring its own live row is a new acquisition too.
        assert_eq!(
            acquire(&store, "node-a", later, 30).await,
            RuntimeLeaseAcquire::Acquired { generation: 4 }
        );
    }

    #[tokio::test]
    async fn concurrent_takeover_and_stale_renewal_never_both_succeed() {
        for _ in 0..20 {
            let store = sqlite_store().await;
            let now = Utc::now();
            acquire(&store, "node-a", now - chrono::Duration::seconds(60), 1).await;
            let leader_a = fence("node-a", 1);
            let (renewed, takeover) = tokio::join!(
                store.renew(&leader_a, now, now + chrono::Duration::seconds(30)),
                acquire(&store, "node-b", now, 30),
            );
            match (renewed.expect("renew"), takeover) {
                (true, RuntimeLeaseAcquire::Standby { .. }) => {
                    assert_eq!(stored_generation(&store).await, 1);
                }
                (false, RuntimeLeaseAcquire::Acquired { generation: 2 }) => {
                    assert_eq!(stored_generation(&store).await, 2);
                }
                other => panic!("renewal and takeover must exclude each other: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_claimant_whose_clock_lags_the_expiry_stays_standby() {
        // Wall-clock skew: B's clock reads 1s before A's expiry although A has
        // stalled. B must not take over until its own clock passes the expiry;
        // the leader's local deadline (TTL - margin) covers that skew.
        let store = sqlite_store().await;
        let now = Utc::now();
        acquire(&store, "node-a", now, 10).await;
        let lagging = now + chrono::Duration::seconds(9);
        assert!(matches!(
            acquire(&store, "node-b", lagging, 30).await,
            RuntimeLeaseAcquire::Standby { .. }
        ));
        assert_eq!(stored_generation(&store).await, 1);
    }

    #[tokio::test]
    async fn renew_requires_matching_owner_and_generation() {
        let store = sqlite_store().await;
        let now = Utc::now();
        acquire(&store, "node-a", now, 30).await;
        let later = now + chrono::Duration::seconds(1);
        let expires = now + chrono::Duration::seconds(31);

        for stale in [fence("node-b", 1), fence("node-a", 0), fence("node-a", 2)] {
            assert!(!store.renew(&stale, later, expires).await.expect("renew"));
        }
        assert!(
            store
                .renew(&fence("node-a", 1), later, expires)
                .await
                .expect("renew")
        );
    }

    #[tokio::test]
    async fn release_requires_matching_fence_and_keeps_the_generation() {
        let store = sqlite_store().await;
        let now = Utc::now();
        acquire(&store, "node-a", now, 30).await;
        for stale in [fence("node-b", 1), fence("node-a", 2)] {
            store.release(&stale, now).await.expect("release");
        }
        assert!(matches!(
            acquire(&store, "node-c", now, 30).await,
            RuntimeLeaseAcquire::Standby { .. }
        ));

        store
            .release(&fence("node-a", 1), now)
            .await
            .expect("release");
        assert_eq!(stored_generation(&store).await, 1, "release never resets");
        assert_eq!(
            acquire(&store, "node-c", now, 30).await,
            RuntimeLeaseAcquire::Acquired { generation: 2 },
            "a released lease is immediately acquirable at the next generation"
        );
    }

    #[tokio::test]
    async fn a_renewal_arriving_after_release_cannot_revive_the_lease() {
        let store = sqlite_store().await;
        let now = Utc::now();
        acquire(&store, "node-a", now, 30).await;
        let leader_a = fence("node-a", 1);
        // The renewal was sent before the release but reaches the database after it.
        let sent = now + chrono::Duration::seconds(1);
        store
            .release(&leader_a, now + chrono::Duration::seconds(2))
            .await
            .expect("release");
        assert!(
            !store
                .renew(&leader_a, sent, sent + chrono::Duration::seconds(30))
                .await
                .expect("renew"),
            "a released lease is not renewable"
        );
        // A claimant whose clock is behind the releaser's still takes over at once.
        assert_eq!(
            acquire(&store, "node-b", now - chrono::Duration::seconds(10), 30).await,
            RuntimeLeaseAcquire::Acquired { generation: 2 }
        );
    }

    #[tokio::test]
    async fn a_naturally_expired_untaken_lease_can_still_be_renewed() {
        let store = sqlite_store().await;
        let now = Utc::now();
        acquire(&store, "node-a", now - chrono::Duration::seconds(60), 1).await;
        assert!(
            store
                .renew(
                    &fence("node-a", 1),
                    now,
                    now + chrono::Duration::seconds(30)
                )
                .await
                .expect("renew")
        );
        assert!(matches!(
            acquire(&store, "node-b", now, 30).await,
            RuntimeLeaseAcquire::Standby { .. }
        ));
        assert_eq!(stored_generation(&store).await, 1);
    }

    #[tokio::test]
    async fn stale_leader_write_is_rejected_after_another_instance_takes_over() {
        let store = sqlite_store().await;
        let now = Utc::now();
        acquire(&store, "node-a", now, 1).await;
        let leader_a = fence("node-a", 1);
        guarded_write(&store, &leader_a, 1)
            .await
            .expect("the current leader may write");

        // A stalls past expiry; B takes over while A still believes it leads.
        acquire(&store, "node-b", now + chrono::Duration::seconds(2), 30).await;
        let error = guarded_write(&store, &leader_a, 2)
            .await
            .expect_err("a superseded fence must be rejected");
        assert!(error.is_superseded());
        assert!(matches!(
            error,
            RuntimeLeaseFenceError::Superseded {
                held: 1,
                current: Some(2)
            }
        ));

        guarded_write(&store, &fence("node-b", 2), 3)
            .await
            .expect("the new leader is not falsely rejected");
        assert_eq!(
            guarded_rows(&store).await,
            vec![1, 3],
            "write 2 rolled back"
        );
    }

    #[tokio::test]
    async fn clean_handoff_has_no_false_rejections() {
        let store = sqlite_store().await;
        let now = Utc::now();
        acquire(&store, "node-a", now, 30).await;
        let leader_a = fence("node-a", 1);
        for (id, at) in [(1, 1), (2, 2)] {
            let at = now + chrono::Duration::seconds(at);
            assert!(
                store
                    .renew(&leader_a, at, at + chrono::Duration::seconds(30))
                    .await
                    .expect("renew")
            );
            guarded_write(&store, &leader_a, id)
                .await
                .expect("renewals keep the fence valid");
        }
        store.release(&leader_a, now).await.expect("release");
        acquire(&store, "node-b", now + chrono::Duration::seconds(3), 30).await;
        guarded_write(&store, &fence("node-b", 2), 3)
            .await
            .expect("new leader writes right after a clean handoff");
        assert!(
            guarded_write(&store, &leader_a, 4)
                .await
                .expect_err("the released fence is stale")
                .is_superseded()
        );
        assert_eq!(guarded_rows(&store).await, vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn fence_check_on_a_missing_or_expired_but_untaken_lease() {
        let store = sqlite_store().await;
        let missing = guarded_write(&store, &fence("node-a", 1), 1)
            .await
            .expect_err("no lease row means no leadership");
        assert!(matches!(
            missing,
            RuntimeLeaseFenceError::Superseded {
                held: 1,
                current: None
            }
        ));

        // Expired but nobody took over: the generation still matches, so the
        // write is safe and allowed (expiry is not part of the fence).
        acquire(
            &store,
            "node-a",
            Utc::now() - chrono::Duration::seconds(60),
            1,
        )
        .await;
        guarded_write(&store, &fence("node-a", 1), 2)
            .await
            .expect("an untaken expired lease still fences correctly");
    }
}
