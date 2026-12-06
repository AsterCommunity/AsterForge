use std::future::Future;
use std::pin::Pin;

use sea_orm_migration::sea_orm::{
    DatabaseConnection, DatabaseExecutor, DatabaseTransaction, DbBackend, DbErr,
    SqliteTransactionMode, TransactionOptions, TransactionTrait,
};

// The network backends' lock sessions need their drivers (#293); a backend this build does not
// compile is refused below like an unsupported one.
#[cfg(feature = "mysql")]
mod mysql;
#[cfg(feature = "postgres")]
mod postgres;

const DEFAULT_MYSQL_LOCK_TIMEOUT_SECONDS: u64 = 300;
const MYSQL_LOCK_NAME_MAX_BYTES: usize = 64;

/// Boxed migration callback future tied to the coordinated database connection.
pub type MigrationFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, DbErr>> + Send + 'a>>;

/// Stable cross-process migration lock configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationLockOptions {
    namespace: String,
    postgres_advisory_key: i64,
    postgres_transaction: bool,
    mysql_timeout_seconds: u64,
}

impl MigrationLockOptions {
    /// Creates options using a deterministic `PostgreSQL` advisory key derived from `namespace`.
    ///
    /// Products migrating from an existing lock implementation should call
    /// [`Self::with_postgres_advisory_key`] to preserve the old key during rolling upgrades.
    pub fn new(namespace: impl Into<String>) -> Self {
        let namespace = namespace.into();
        Self {
            postgres_advisory_key: stable_advisory_key(&namespace),
            namespace,
            postgres_transaction: true,
            mysql_timeout_seconds: DEFAULT_MYSQL_LOCK_TIMEOUT_SECONDS,
        }
    }

    /// Overrides the `PostgreSQL` advisory key while preserving the shared namespace for `MySQL`.
    #[must_use]
    pub const fn with_postgres_advisory_key(mut self, key: i64) -> Self {
        self.postgres_advisory_key = key;
        self
    }

    /// Controls the `PostgreSQL` callback transaction (default: true).
    /// Disable for migrators containing `CREATE INDEX CONCURRENTLY` or independently
    /// committed backfills. The dedicated session still owns the migration lock.
    #[must_use]
    pub const fn with_postgres_transaction(mut self, enabled: bool) -> Self {
        self.postgres_transaction = enabled;
        self
    }

    /// Overrides the `MySQL` named-lock wait timeout in whole seconds.
    #[must_use]
    pub const fn with_mysql_timeout_seconds(mut self, seconds: u64) -> Self {
        self.mysql_timeout_seconds = seconds;
        self
    }

    /// Returns the stable product namespace used for `MySQL` named locks.
    #[must_use]
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Returns the `PostgreSQL` advisory-lock key.
    #[must_use]
    pub const fn postgres_advisory_key(&self) -> i64 {
        self.postgres_advisory_key
    }

    /// Returns the `MySQL` named-lock wait timeout in seconds.
    #[must_use]
    pub const fn mysql_timeout_seconds(&self) -> u64 {
        self.mysql_timeout_seconds
    }

    fn validate(&self) -> Result<(), DbErr> {
        if self.namespace.is_empty() || self.namespace.len() > MYSQL_LOCK_NAME_MAX_BYTES {
            return Err(DbErr::Custom(format!(
                "migration lock namespace must contain 1-{MYSQL_LOCK_NAME_MAX_BYTES} bytes"
            )));
        }
        if self.namespace.contains('\0') {
            return Err(DbErr::Custom(
                "migration lock namespace must not contain NUL bytes".to_string(),
            ));
        }
        i64::try_from(self.mysql_timeout_seconds).map_err(|_| {
            DbErr::Custom("MySQL migration lock timeout exceeds signed 64-bit range".to_string())
        })?;
        Ok(())
    }
}

/// Runs a product migration callback while holding the backend's process-wide migration lock.
///
/// Products migrate through [`crate::run_product_migrations`], which runs the Forge migrations
/// and the product migrator inside this lock and returns the `ForgeReady` proof. Call this
/// directly only to coordinate the migrations yourself; the callback must then run the Forge
/// migrations first.
///
/// `PostgreSQL` acquires a session advisory lock without opening a waiting transaction;
/// the callback is transactional unless explicitly disabled in the options. `MySQL`
/// uses a dedicated session and named lock without a DDL transaction. `SQLite` runs
/// the callback in a `BEGIN IMMEDIATE` transaction: the database write lock is the
/// migration lock, and a concurrent starter waits for it up to the busy timeout.
///
/// # Errors
///
/// Returns an error when lock options are invalid, the backend is unsupported, connection,
/// transaction, or lock operations fail, the callback fails, or transactional finalization fails.
pub async fn with_migration_lock<T, F>(
    database: &DatabaseConnection,
    options: &MigrationLockOptions,
    operation: F,
) -> Result<T, DbErr>
where
    F: for<'a> FnOnce(DatabaseExecutor<'a>) -> MigrationFuture<'a, T>,
{
    options.validate()?;
    match database.get_database_backend() {
        #[cfg(feature = "postgres")]
        DbBackend::Postgres => postgres::run_migration(database, options, operation).await,
        DbBackend::Sqlite => run_transactional_migration(database, operation).await,
        #[cfg(feature = "mysql")]
        DbBackend::MySql => mysql::run_migration(database, options, operation).await,
        backend => Err(DbErr::Custom(format!(
            "unsupported database backend for migration coordination: {backend:?} (a backend \
             this build does not compile is unsupported; see aster_forge_db_migration's \
             `sqlite`, `postgres` and `mysql` features)"
        ))),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "SeaORM migrations report DbErr; the applied-migration table, not the commit \
              acknowledgement, decides whether a migration ran"
)]
async fn run_transactional_migration<T, F>(
    database: &DatabaseConnection,
    operation: F,
) -> Result<T, DbErr>
where
    F: for<'a> FnOnce(DatabaseExecutor<'a>) -> MigrationFuture<'a, T>,
{
    // `BEGIN IMMEDIATE` takes the write lock up front, so a second process waits (up to the
    // connection's busy timeout) instead of failing to upgrade a read lock halfway through.
    let transaction = database
        .begin_with_options(TransactionOptions {
            sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
            ..TransactionOptions::default()
        })
        .await?;
    let operation_result = operation((&transaction).into()).await;

    match operation_result {
        Ok(value) => {
            transaction.commit().await?;
            Ok(value)
        }
        Err(error) => rollback_preserving_error(transaction, error).await,
    }
}

async fn rollback_preserving_error<T>(
    transaction: DatabaseTransaction,
    error: DbErr,
) -> Result<T, DbErr> {
    if let Err(rollback_error) = transaction.rollback().await {
        aster_forge_logging::warn!(
            rollback_error = &rollback_error as &dyn std::error::Error,
            "failed to rollback migration transaction after callback error"
        );
    }
    Err(error)
}

fn stable_advisory_key(namespace: &str) -> i64 {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

    let hash = namespace.bytes().fold(FNV_OFFSET_BASIS, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(FNV_PRIME)
    });
    i64::from_be_bytes(hash.to_be_bytes())
}

#[cfg(test)]
mod tests {
    use sea_orm_migration::sea_orm::{ConnectionTrait, Database, DbErr};

    use super::{MigrationLockOptions, stable_advisory_key, with_migration_lock};

    #[test]
    fn advisory_key_is_stable_and_namespace_sensitive() {
        assert_eq!(
            stable_advisory_key("aster_drive:database_migrations"),
            stable_advisory_key("aster_drive:database_migrations")
        );
        assert_ne!(
            stable_advisory_key("aster_drive:database_migrations"),
            stable_advisory_key("aster_yggdrasil:database_migrations")
        );
    }

    #[test]
    fn migration_lock_options_validate_namespace_boundaries() {
        assert!(MigrationLockOptions::new("a").validate().is_ok());
        assert!(MigrationLockOptions::new("a".repeat(64)).validate().is_ok());
        assert!(MigrationLockOptions::new("").validate().is_err());
        assert!(
            MigrationLockOptions::new("a".repeat(65))
                .validate()
                .is_err()
        );
        assert!(MigrationLockOptions::new("bad\0name").validate().is_err());
    }

    #[tokio::test]
    async fn sqlite_callback_commits_on_success() {
        let database = Database::connect("sqlite::memory:").await.unwrap();
        with_migration_lock(
            &database,
            &MigrationLockOptions::new("sqlite-success"),
            |transaction| {
                Box::pin(async move {
                    transaction
                        .execute_unprepared("CREATE TABLE example (id INTEGER PRIMARY KEY)")
                        .await?;
                    Ok(())
                })
            },
        )
        .await
        .unwrap();

        database
            .execute_unprepared("INSERT INTO example (id) VALUES (1)")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn sqlite_callback_error_rolls_back_and_is_preserved() {
        let database = Database::connect("sqlite::memory:").await.unwrap();
        let error = with_migration_lock(
            &database,
            &MigrationLockOptions::new("sqlite-error"),
            |transaction| {
                Box::pin(async move {
                    transaction
                        .execute_unprepared("CREATE TABLE rolled_back (id INTEGER PRIMARY KEY)")
                        .await?;
                    Err::<(), _>(DbErr::Custom("product migration failed".to_string()))
                })
            },
        )
        .await
        .unwrap_err();

        assert_eq!(error.to_string(), "Custom Error: product migration failed");
        assert!(
            database
                .execute_unprepared("INSERT INTO rolled_back (id) VALUES (1)")
                .await
                .is_err()
        );
    }
}
