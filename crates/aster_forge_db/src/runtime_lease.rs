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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use sea_orm::sea_query::{Alias, ColumnDef, Table, TableCreateStatement, TableDropStatement};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseBackend, DatabaseConnection,
    DatabaseTransaction, EntityTrait, QueryFilter, Set, Statement, sea_query::Expr,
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

/// Name of the Forge migration that creates `runtime_leases` when it is missing.
///
/// Forge's infrastructure-table migrations ship in
/// `aster_forge_db_migration::forge_migrations()`; their names are a persistent
/// contract recorded in each product's migration history.
pub const FORGE_RUNTIME_LEASES_MIGRATION: &str = "forge_m20261201_000001_runtime_leases";
/// Name of the Forge migration that adds the `generation` fencing column.
pub const FORGE_RUNTIME_LEASE_GENERATION_MIGRATION: &str =
    "forge_m20261201_000002_runtime_lease_generation";

/// Builds the original `runtime_leases` table creation statement (without `generation`).
///
/// The shape is frozen because shipped product migrations call it. New
/// products do not need it: registering
/// `aster_forge_db_migration::forge_migrations()` creates the table and adds
/// every later Forge column.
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

/// Errors returned by [`RuntimeLeaseDbStore`].
#[derive(Debug, thiserror::Error)]
pub enum RuntimeLeaseStoreError {
    /// The database lacks part of the Forge-owned `runtime_leases` schema.
    ///
    /// The product has not registered
    /// `aster_forge_db_migration::forge_migrations()` in its Migrator (or has
    /// not run it yet). The store never falls back to the old schema.
    #[error(
        "runtime lease schema is missing {missing}; register \
         aster_forge_db_migration::forge_migrations() in the product Migrator and run \
         migration `{migration}`"
    )]
    SchemaOutdated {
        /// What is missing, such as ``column `runtime_leases.generation` ``.
        missing: &'static str,
        /// Name of the Forge migration that provides it.
        migration: &'static str,
    },
    /// The lease's generation reached `i64::MAX`; acquiring it again would
    /// reissue a fence that older holders may still carry. An operator must
    /// retire the lease id (all its holders stopped) before it can be reused.
    #[error("runtime lease generation is exhausted")]
    GenerationExhausted,
    /// A database operation failed.
    #[error(transparent)]
    Database(#[from] DbError),
}

impl RuntimeLeaseStoreError {
    /// Whether the error reports a missing Forge migration.
    #[must_use]
    pub const fn is_schema_outdated(&self) -> bool {
        matches!(self, Self::SchemaOutdated { .. })
    }
}

/// SeaORM-backed implementation of [`RuntimeLeaseStore`].
///
/// The first operation verifies that the `runtime_leases` table has every
/// column this store writes and fails with
/// [`RuntimeLeaseStoreError::SchemaOutdated`] otherwise. A successful check is
/// remembered for the store and its clones; a failed one is repeated on the
/// next operation, so running the migration later is picked up without a
/// restart.
#[derive(Clone)]
pub struct RuntimeLeaseDbStore {
    db: DatabaseConnection,
    schema_verified: Arc<AtomicBool>,
}

impl RuntimeLeaseDbStore {
    /// Creates a runtime lease store from a `SeaORM` database connection.
    #[must_use]
    pub fn new(db: DatabaseConnection) -> Self {
        Self {
            db,
            schema_verified: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Returns the underlying database connection.
    #[must_use]
    pub const fn db(&self) -> &DatabaseConnection {
        &self.db
    }

    /// Verifies the `runtime_leases` schema now, for products that want to
    /// fail fast at startup instead of on the first lease operation.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeLeaseStoreError::SchemaOutdated`] naming the missing
    /// Forge migration, or [`RuntimeLeaseStoreError::Database`] when the
    /// catalog query fails.
    pub async fn verify_schema(&self) -> Result<(), RuntimeLeaseStoreError> {
        if self.schema_verified.load(Ordering::Acquire) {
            return Ok(());
        }
        check_runtime_lease_schema(&self.db).await?;
        self.schema_verified.store(true, Ordering::Release);
        Ok(())
    }
}

#[async_trait::async_trait]
impl RuntimeLeaseStore for RuntimeLeaseDbStore {
    type Error = RuntimeLeaseStoreError;

    async fn try_acquire(
        &self,
        claim: RuntimeLeaseClaim<'_>,
    ) -> std::result::Result<RuntimeLeaseAcquire, Self::Error> {
        self.verify_schema().await?;
        try_insert_lease(&self.db, claim).await
    }

    async fn renew(
        &self,
        fence: &RuntimeLeaseFence,
        now: chrono::DateTime<chrono::Utc>,
        expires_at: chrono::DateTime<chrono::Utc>,
    ) -> std::result::Result<bool, Self::Error> {
        self.verify_schema().await?;
        Ok(renew_lease(&self.db, fence, now, expires_at).await?)
    }

    async fn release(
        &self,
        fence: &RuntimeLeaseFence,
        now: chrono::DateTime<chrono::Utc>,
    ) -> std::result::Result<(), Self::Error> {
        self.verify_schema().await?;
        Ok(release_lease(&self.db, fence, now).await?)
    }
}

/// Checks the catalog for the `runtime_leases` table and its `generation` column.
///
/// One cheap catalog query per check, portable across the three backends:
/// `to_regclass` (the connection's `search_path`, exactly how the unqualified
/// lease SQL resolves the table) plus `pg_attribute` on `PostgreSQL`,
/// `information_schema` scoped to the current database on `MySQL`, and
/// `pragma_table_info` on `SQLite`.
async fn check_runtime_lease_schema(db: &DatabaseConnection) -> Result<(), RuntimeLeaseStoreError> {
    let backend = db.get_database_backend();
    let sql = match backend {
        // Resolve the table through the connection's search_path, exactly as
        // the unqualified lease SQL does, then check the column on that relation.
        DatabaseBackend::Postgres => concat!(
            "SELECT CAST(CASE WHEN to_regclass($1::text) IS NULL THEN 0 ELSE 1 END AS BIGINT) ",
            "AS table_columns, CAST((SELECT COUNT(*) FROM pg_attribute ",
            "WHERE attrelid = to_regclass($1::text) AND attname::text = $2::text ",
            "AND attnum > 0 AND NOT attisdropped) AS BIGINT) AS generation_columns"
        ),
        DatabaseBackend::MySql => concat!(
            "SELECT CAST(COUNT(*) AS SIGNED) AS table_columns, ",
            "CAST(COALESCE(SUM(CASE WHEN column_name = ? THEN 1 ELSE 0 END), 0) AS SIGNED) ",
            "AS generation_columns FROM information_schema.columns ",
            "WHERE table_schema = DATABASE() AND table_name = ?"
        ),
        _ => concat!(
            "SELECT COUNT(*) AS table_columns, ",
            "COALESCE(SUM(CASE WHEN name = ?2 THEN 1 ELSE 0 END), 0) AS generation_columns ",
            "FROM pragma_table_info(?1)"
        ),
    };
    let values: Vec<sea_orm::Value> = if backend == DatabaseBackend::MySql {
        vec![
            RUNTIME_LEASE_GENERATION_COLUMN.into(),
            RUNTIME_LEASES_TABLE.into(),
        ]
    } else {
        vec![
            RUNTIME_LEASES_TABLE.into(),
            RUNTIME_LEASE_GENERATION_COLUMN.into(),
        ]
    };
    let row = db
        .query_one_raw(Statement::from_sql_and_values(backend, sql, values))
        .await
        .map_err(DbError::from)?
        .ok_or_else(|| DbError::database_operation("runtime lease schema check returned no row"))?;
    let table_columns: i64 = row.try_get("", "table_columns").map_err(DbError::from)?;
    let generation_columns: i64 = row
        .try_get("", "generation_columns")
        .map_err(DbError::from)?;
    if table_columns == 0 {
        return Err(RuntimeLeaseStoreError::SchemaOutdated {
            missing: "table `runtime_leases`",
            migration: FORGE_RUNTIME_LEASES_MIGRATION,
        });
    }
    if generation_columns == 0 {
        return Err(RuntimeLeaseStoreError::SchemaOutdated {
            missing: "column `runtime_leases.generation`",
            migration: FORGE_RUNTIME_LEASE_GENERATION_MIGRATION,
        });
    }
    Ok(())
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
        Entity, FORGE_RUNTIME_LEASE_GENERATION_MIGRATION, FORGE_RUNTIME_LEASES_MIGRATION,
        RuntimeLeaseDbStore, RuntimeLeaseFenceError, RuntimeLeaseStoreError,
        check_runtime_lease_fence, create_runtime_leases_table,
    };
    use crate::transaction::with_transaction;

    const LEASE: &str = "aster.test";

    fn single_connection_memory() -> ConnectOptions {
        let mut options = ConnectOptions::new("sqlite::memory:");
        options.max_connections(1);
        options
    }

    /// The current table shape, as `forge_migrations()` leaves it (that path
    /// is tested end to end in `aster_forge_db_migration`).
    async fn sqlite_store() -> RuntimeLeaseDbStore {
        // One connection, so every handle sees the same in-memory database.
        let db = Database::connect(single_connection_memory())
            .await
            .expect("sqlite memory database should connect");
        let backend = db.get_database_backend();
        db.execute(&sea_orm::Schema::new(backend).create_table_from_entity(Entity))
            .await
            .expect("runtime leases table should be created");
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

    async fn old_shape_store() -> RuntimeLeaseDbStore {
        let db = Database::connect(single_connection_memory())
            .await
            .expect("sqlite memory database should connect");
        db.execute(&create_runtime_leases_table(DatabaseBackend::Sqlite))
            .await
            .expect("old table shape");
        RuntimeLeaseDbStore::new(db)
    }

    async fn lease_rows(store: &RuntimeLeaseDbStore) -> i64 {
        store
            .db()
            .query_one_raw(sea_orm::Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT COUNT(*) FROM runtime_leases",
            ))
            .await
            .expect("count")
            .expect("row")
            .try_get_by_index::<i64>(0)
            .expect("count")
    }

    #[tokio::test]
    async fn store_refuses_a_table_without_the_generation_column() {
        let store = old_shape_store().await;
        let error = store
            .try_acquire(claim("node-a", Utc::now(), 30))
            .await
            .expect_err("old schema must not be used");
        assert!(error.is_schema_outdated());
        assert!(matches!(
            error,
            RuntimeLeaseStoreError::SchemaOutdated {
                missing: "column `runtime_leases.generation`",
                migration: FORGE_RUNTIME_LEASE_GENERATION_MIGRATION,
            }
        ));
        let message = error.to_string();
        assert!(message.contains("forge_migrations()"), "{message}");
        assert!(
            message.contains(FORGE_RUNTIME_LEASE_GENERATION_MIGRATION),
            "{message}"
        );
        // Renew and release are guarded too, and nothing was written.
        let stale = fence("node-a", 1);
        assert!(
            store
                .renew(&stale, Utc::now(), Utc::now())
                .await
                .unwrap_err()
                .is_schema_outdated()
        );
        assert!(
            store
                .release(&stale, Utc::now())
                .await
                .unwrap_err()
                .is_schema_outdated()
        );
        assert_eq!(lease_rows(&store).await, 0);
    }

    #[tokio::test]
    async fn store_refuses_a_missing_table() {
        let db = Database::connect(single_connection_memory())
            .await
            .expect("sqlite memory database should connect");
        let error = RuntimeLeaseDbStore::new(db)
            .verify_schema()
            .await
            .expect_err("no table");
        assert!(matches!(
            error,
            RuntimeLeaseStoreError::SchemaOutdated {
                missing: "table `runtime_leases`",
                migration: FORGE_RUNTIME_LEASES_MIGRATION,
            }
        ));
    }

    #[tokio::test]
    async fn current_schema_passes_the_check() {
        let store = sqlite_store().await;
        store.verify_schema().await.expect("current schema");
    }

    #[tokio::test]
    async fn a_failed_check_is_retried_and_a_passed_check_is_remembered_per_store() {
        let store = old_shape_store().await;
        assert!(
            store
                .verify_schema()
                .await
                .unwrap_err()
                .is_schema_outdated()
        );
        // The product runs the migration while the process keeps running.
        store
            .db()
            .execute_unprepared(
                "ALTER TABLE runtime_leases ADD COLUMN generation integer NOT NULL DEFAULT 0",
            )
            .await
            .expect("add column");
        assert_eq!(
            store
                .try_acquire(claim("node-a", Utc::now(), 30))
                .await
                .expect("acquire after migrating"),
            RuntimeLeaseAcquire::Acquired { generation: 1 }
        );
        // Clones share the verified flag, so no further catalog query runs;
        // renaming the table away proves the check is not repeated.
        let clone = store.clone();
        store
            .db()
            .execute_unprepared("ALTER TABLE runtime_leases RENAME TO runtime_leases_gone")
            .await
            .expect("rename");
        clone
            .verify_schema()
            .await
            .expect("verified once per store");
        assert!(
            RuntimeLeaseDbStore::new(store.db().clone())
                .verify_schema()
                .await
                .unwrap_err()
                .is_schema_outdated(),
            "a new store checks again"
        );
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
    async fn concurrent_reacquisitions_by_the_same_owner_have_exactly_one_winner() {
        // Same owner on both sides, so `owner_or_expired` holds for every
        // contender and only the generation compare-and-set separates them.
        // A contender reading after another won reacquires with the next
        // generation; no two contenders may get the same one.
        for _ in 0..20 {
            let store = sqlite_store().await;
            let now = Utc::now();
            acquire(&store, "node-a", now, 30).await;
            let contenders = (0..8).map(|_| store.try_acquire(claim("node-a", now, 30)));
            let results = futures::future::join_all(contenders).await;
            let winners: Vec<i64> = results
                .into_iter()
                .filter_map(|result| match result.expect("acquire") {
                    RuntimeLeaseAcquire::Acquired { generation } => Some(generation),
                    RuntimeLeaseAcquire::Standby { .. } => None,
                })
                .collect();
            let mut winners = winners;
            winners.sort_unstable();
            let expected: Vec<i64> = (2..).take(winners.len()).collect();
            assert_eq!(winners.first(), Some(&2), "at least one contender wins");
            assert_eq!(winners, expected, "no generation is handed out twice");
            assert_eq!(Some(&stored_generation(&store).await), winners.last());
        }
    }

    #[tokio::test]
    async fn an_exhausted_generation_is_refused_instead_of_reissued() {
        let store = sqlite_store().await;
        let now = Utc::now();
        acquire(&store, "node-a", now - chrono::Duration::seconds(60), 1).await;
        store
            .db()
            .execute_unprepared(&format!(
                "UPDATE runtime_leases SET generation = {}",
                i64::MAX
            ))
            .await
            .expect("exhaust");
        for owner in ["node-a", "node-b"] {
            let error = store
                .try_acquire(claim(owner, now, 30))
                .await
                .expect_err("no generation left");
            assert!(matches!(error, RuntimeLeaseStoreError::GenerationExhausted));
        }
        assert_eq!(stored_generation(&store).await, i64::MAX);
        let row = Entity::find_by_id(LEASE.to_string())
            .one(store.db())
            .await
            .expect("row")
            .expect("row exists");
        assert_eq!(row.owner_id, "node-a", "the row is left untouched");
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
