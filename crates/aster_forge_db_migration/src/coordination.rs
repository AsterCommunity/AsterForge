use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};

use aster_forge_db::{DatabaseErrorKind, DbError, DbErrorKind, DriverError, DriverStage};
use aster_forge_logging::Instrument as _;
use aster_forge_utils::numbers::duration_to_u64_millis_saturating;
use sea_orm_migration::sea_orm::{
    ConnectionTrait as _, DatabaseConnection, DatabaseExecutor, DatabaseTransaction, DbBackend,
    DbErr, SqliteTransactionMode, TransactionOptions, TransactionTrait,
};

use crate::forge::{ProductContext, ProductPreflight, UpgradeFloor};

// The network backends' lock sessions need their drivers (#293); a backend this build does not
// compile is refused below like an unsupported one.
#[cfg(feature = "mysql")]
mod mysql;
#[cfg(feature = "postgres")]
mod postgres;

const DEFAULT_LOCK_TIMEOUT_SECONDS: u64 = 300;
const MYSQL_LOCK_NAME_MAX_BYTES: usize = 64;

/// Boxed migration callback future tied to the coordinated database connection.
pub type MigrationFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, DbErr>> + Send + 'a>>;

/// Why [`with_migration_lock`] failed.
///
/// `Display` names the step only; a driver failure is a [`DriverError`] source, which prints only
/// its stage, codes and kind.
#[derive(Debug, thiserror::Error)]
pub enum MigrationLockError {
    /// The options were refused before any database access.
    #[error("invalid migration lock options: {0}")]
    InvalidOptions(MigrationLockOptionsProblem),
    /// This build has no migration lock for the backend: it does not compile it (features
    /// `sqlite`, `postgres` and `mysql`), or Forge does not support it.
    #[error("no migration lock for the {backend:?} backend in this build")]
    UnsupportedBackend {
        /// The connection's backend.
        backend: DbBackend,
    },
    /// Another instance held the migration lock for the whole wait: `PostgreSQL`'s advisory
    /// lock and `MySQL`'s `GET_LOCK` for [`MigrationLockOptions::lock_timeout_seconds`], or
    /// `SQLite`'s `BEGIN IMMEDIATE` (the database write lock is the migration lock there) for
    /// the connection's busy timeout. Nothing was migrated; starting again after the other
    /// instance finished succeeds.
    #[error("another instance held the migration lock for the whole wait")]
    Timeout,
    /// `MySQL`'s `RELEASE_LOCK` found the lock not held by the migration session.
    #[error("the MySQL migration lock was not held by the migration session at release")]
    NotHeld,
    /// A lock query returned no row, `NULL` or a value of an unexpected type.
    #[error("the migration lock {step} query returned no usable value")]
    UnexpectedResult {
        /// The lock step.
        step: MigrationLockStep,
    },
    /// Connecting the lock session, a lock statement, or beginning the migration transaction
    /// failed.
    #[error("the migration lock session failed")]
    Database(#[source] DriverError),
    /// Committing the migration transaction failed and Forge's commit outcome classification
    /// proved the transaction did not commit (a deadlock, a serialization failure, an integrity
    /// constraint checked at `COMMIT` on `PostgreSQL` or `SQLite`, or a `PostgreSQL` probe that
    /// found the transaction aborted). Nothing was committed.
    #[error("committing the migration transaction failed; it did not commit")]
    CommitRolledBack(#[source] DbError),
    /// Committing the migration transaction failed without evidence that the server rolled
    /// back, so the migration may have been applied. Restart and check the migration history
    /// before migrating again.
    #[error(
        "the migration transaction commit outcome is unknown: it may have committed; restart and check the migration history"
    )]
    CommitOutcomeUnknown(#[source] DbError),
    /// The migration callback failed. Inside the transactional run (`SQLite`, and `PostgreSQL`
    /// unless [`MigrationLockOptions::without_postgres_transaction`] turned it off) it was rolled back.
    #[error("the migration failed")]
    Migration(#[source] DriverError),
}

impl MigrationLockError {
    /// The full diagnostic, with the driver's own message: the failed lock or transaction
    /// statement, or the callback's `DbErr`. `Display` and `Debug` leave it out.
    ///
    /// **For the operator at startup only (the console or the startup log). Never return it to a
    /// client, an HTTP response, an API error body or any user-facing surface: it may contain SQL
    /// fragments, values and connection details.**
    #[must_use]
    pub fn operator_detail(&self) -> aster_forge_utils::error::OperatorDetail<'_> {
        crate::operator_detail::operator_detail(self)
    }
}

/// Why [`MigrationLockOptions`] were refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MigrationLockOptionsProblem {
    /// The namespace is empty or longer than `MySQL`'s 64-byte lock names.
    NamespaceLength,
    /// The namespace contains a NUL byte.
    NamespaceContainsNul,
    /// The lock timeout does not fit `MySQL`'s signed 64-bit `GET_LOCK` argument.
    LockTimeoutOutOfRange,
}

impl std::fmt::Display for MigrationLockOptionsProblem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NamespaceLength => write!(
                formatter,
                "the namespace must contain 1-{MYSQL_LOCK_NAME_MAX_BYTES} bytes"
            ),
            Self::NamespaceContainsNul => {
                formatter.write_str("the namespace must not contain NUL bytes")
            }
            Self::LockTimeoutOutOfRange => {
                formatter.write_str("the migration lock timeout exceeds the signed 64-bit range")
            }
        }
    }
}

/// A step of the migration lock, named in [`MigrationLockError::UnexpectedResult`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MigrationLockStep {
    /// Taking the lock.
    Acquire,
    /// Releasing the lock.
    Release,
}

impl std::fmt::Display for MigrationLockStep {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Acquire => "acquire",
            Self::Release => "release",
        })
    }
}

/// A failed lock or transaction statement at `stage`.
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn lock_session(stage: DriverStage) -> impl FnOnce(DbErr) -> MigrationLockError {
    move |error| MigrationLockError::Database(DriverError::new(stage, error))
}

/// Maps a failed migration `COMMIT`, already classified by
/// [`aster_forge_db::transaction::commit`], to the error the operator sees: an unknown outcome
/// may have applied the migration and points at the history; every other failure did not commit.
fn commit_failure(error: DbError) -> MigrationLockError {
    match error.kind() {
        DbErrorKind::OutcomeUnknown => MigrationLockError::CommitOutcomeUnknown(error),
        DbErrorKind::RolledBack | DbErrorKind::Unavailable => {
            MigrationLockError::CommitRolledBack(error)
        }
    }
}

/// How the `PostgreSQL` migration callback runs on the locked session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PostgresCallback {
    /// In one transaction, rolled back on failure (the default).
    InTransaction,
    /// Without an outer transaction ([`MigrationLockOptions::without_postgres_transaction`]).
    Direct,
}

/// Stable cross-process migration lock configuration, and what the product declares about its
/// upgrades: the floor, the install markers and the preflight.
#[derive(Debug, Clone)]
pub struct MigrationLockOptions {
    namespace: String,
    postgres_advisory_key: i64,
    postgres_callback: PostgresCallback,
    lock_timeout_seconds: u64,
    upgrade_floor: Option<UpgradeFloor>,
    existing_install_markers: &'static [&'static str],
    preflight: Option<ProductPreflight>,
    product_context: ProductContext,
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
            postgres_callback: PostgresCallback::InTransaction,
            lock_timeout_seconds: DEFAULT_LOCK_TIMEOUT_SECONDS,
            upgrade_floor: None,
            existing_install_markers: &[],
            preflight: None,
            product_context: ProductContext::default(),
        }
    }

    /// Overrides the `PostgreSQL` advisory key while preserving the shared namespace for `MySQL`.
    ///
    /// TODO(1.0): kept so a product migrating from its own lock implementation keeps the old
    /// `PostgreSQL` advisory key during a rolling upgrade; remove when every product's deployed
    /// instances take the key `Self::new` derives from the namespace (#399).
    #[must_use]
    pub const fn with_postgres_advisory_key(mut self, key: i64) -> Self {
        self.postgres_advisory_key = key;
        self
    }

    /// Runs the `PostgreSQL` callback outside a transaction (by default it runs in one), for
    /// migrators containing `CREATE INDEX CONCURRENTLY` or independently committed backfills.
    /// The dedicated session still owns the migration lock.
    #[must_use]
    pub const fn without_postgres_transaction(mut self) -> Self {
        self.postgres_callback = PostgresCallback::Direct;
        self
    }

    /// Overrides the migration lock wait timeout in whole seconds: `PostgreSQL`'s advisory
    /// lock poll and `MySQL`'s `GET_LOCK` both wait up to this long before returning
    /// [`MigrationLockError::Timeout`]. `SQLite` keeps using the connection's busy timeout.
    #[must_use]
    pub const fn with_lock_timeout_seconds(mut self, seconds: u64) -> Self {
        self.lock_timeout_seconds = seconds;
        self
    }

    /// Declares the product's upgrade floor: [`crate::run_product_migrations`] refuses, before
    /// any migration runs, a database whose product history is not empty and lacks
    /// `floor.migration()` ([`crate::ForgeMigrationsError::BelowUpgradeFloor`]), telling the
    /// operator to upgrade to `floor.release()` first. A floor that names none of the product's
    /// migrations is refused before any database access
    /// ([`crate::ForgeMigrationsError::UnknownUpgradeFloor`]). [`with_migration_lock`] alone
    /// does not read it.
    #[must_use]
    pub const fn with_upgrade_floor(mut self, floor: UpgradeFloor) -> Self {
        self.upgrade_floor = Some(floor);
        self
    }

    /// Declares the tables whose presence proves an existing installation of the product (its
    /// core tables, such as `users`): [`crate::run_product_migrations`] refuses, before any
    /// migration runs, a database whose product history is empty while one of them exists
    /// ([`crate::ForgeMigrationsError::UnanchoredProductHistory`]), instead of treating it as new
    /// and failing partway through the first migration. A Forge table or the history table
    /// itself is no marker: the run creates them. [`with_migration_lock`] alone does not read it.
    #[must_use]
    pub const fn with_existing_install_markers(mut self, tables: &'static [&'static str]) -> Self {
        self.existing_install_markers = tables;
        self
    }

    /// Declares the product's upgrade preflight ([`ProductPreflight`]): every check that refuses an
    /// upgrade its data cannot take belongs in it. [`crate::run_product_migrations`] (and
    /// `testing::run_product_migrations_until`) calls it under the migration lock, after both
    /// histories are classified and before the first Forge entry runs, whenever the run applies
    /// product migrations. A refusal stops the run with
    /// [`crate::ForgeMigrationsError::PreflightRefused`] and nothing changed, on every backend.
    /// [`with_migration_lock`] alone does not read it.
    #[must_use]
    pub const fn with_preflight(mut self, preflight: ProductPreflight) -> Self {
        self.preflight = Some(preflight);
        self
    }

    /// The product's upgrade preflight, if it declared one.
    pub(crate) const fn preflight(&self) -> Option<ProductPreflight> {
        self.preflight
    }

    /// Sets the product's runtime context for the upgrade run ([`ProductContext`], usually the
    /// key a product migration decrypts its legacy rows with): [`ProductPreflight`] receives it,
    /// and a product migration's `up` reads it with [`ProductContext::current`].
    /// [`crate::run_product_migrations`] (and `testing::run_product_migrations_until`) scopes it
    /// around the whole run; [`with_migration_lock`] alone does not read it.
    #[must_use]
    pub fn with_product_context(mut self, context: ProductContext) -> Self {
        self.product_context = context;
        self
    }

    /// The product's runtime context.
    pub(crate) const fn product_context(&self) -> &ProductContext {
        &self.product_context
    }

    /// The tables that prove an existing installation; empty when the product declared none.
    #[must_use]
    pub const fn existing_install_markers(&self) -> &'static [&'static str] {
        self.existing_install_markers
    }

    /// The product's upgrade floor, if it declared one.
    #[must_use]
    pub const fn upgrade_floor(&self) -> Option<UpgradeFloor> {
        self.upgrade_floor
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

    /// Returns the migration lock wait timeout in seconds.
    #[must_use]
    pub const fn lock_timeout_seconds(&self) -> u64 {
        self.lock_timeout_seconds
    }

    fn validate(&self) -> Result<(), MigrationLockError> {
        let problem =
            if self.namespace.is_empty() || self.namespace.len() > MYSQL_LOCK_NAME_MAX_BYTES {
                MigrationLockOptionsProblem::NamespaceLength
            } else if self.namespace.contains('\0') {
                MigrationLockOptionsProblem::NamespaceContainsNul
            } else if self.mysql_lock_timeout().is_none() {
                MigrationLockOptionsProblem::LockTimeoutOutOfRange
            } else {
                return Ok(());
            };
        Err(MigrationLockError::InvalidOptions(problem))
    }

    /// The lock timeout as `MySQL`'s `GET_LOCK` argument; `None` beyond `i64::MAX`.
    pub(crate) fn mysql_lock_timeout(&self) -> Option<i64> {
        i64::try_from(self.lock_timeout_seconds).ok()
    }
}

/// Runs a product migration callback while holding the backend's process-wide migration lock.
///
/// Products migrate through [`crate::run_product_migrations`], which runs the Forge migrations
/// and the product migrator inside this lock and returns the `ForgeReady` proof. Call this
/// directly only to coordinate the migrations yourself; the callback must then run the Forge
/// migrations first.
///
/// `PostgreSQL` acquires a session advisory lock without opening a waiting transaction, polling
/// up to [`MigrationLockOptions::lock_timeout_seconds`]; the callback is transactional unless
/// explicitly disabled in the options. `MySQL` uses a dedicated session and named lock without
/// a DDL transaction, waiting up to the same timeout. `SQLite` runs the callback in a
/// `BEGIN IMMEDIATE` transaction: the database write lock is the migration lock, and a
/// concurrent starter waits for it up to the busy timeout.
///
/// # Errors
///
/// [`MigrationLockError::InvalidOptions`] and [`MigrationLockError::UnsupportedBackend`] before
/// any database access, [`MigrationLockError::Timeout`] when another instance held the lock for
/// the whole wait, [`MigrationLockError::Migration`] when the callback failed, and the other
/// variants when the lock session or the migration transaction failed.
pub async fn with_migration_lock<T, F>(
    database: &DatabaseConnection,
    options: &MigrationLockOptions,
    operation: F,
) -> Result<T, MigrationLockError>
where
    F: for<'a> FnOnce(DatabaseExecutor<'a>) -> MigrationFuture<'a, T>,
{
    options.validate()?;
    let backend = database.get_database_backend();
    let span = aster_forge_logging::span!(
        DEBUG,
        "migration_lock",
        backend = aster_forge_db::backend_name(backend),
        namespace = options.namespace()
    );
    async move {
        match backend {
            #[cfg(feature = "postgres")]
            DbBackend::Postgres => postgres::run_migration(database, options, operation).await,
            DbBackend::Sqlite => run_transactional_migration(database, operation).await,
            #[cfg(feature = "mysql")]
            DbBackend::MySql => mysql::run_migration(database, options, operation).await,
            backend => Err(MigrationLockError::UnsupportedBackend { backend }),
        }
    }
    .instrument(span)
    .await
}

/// How long a `SQLite` `BEGIN IMMEDIATE` may take before it counts as waiting for the migration
/// lock: the driver retries the write lock inside its busy handler, so no try fails at once.
const SQLITE_LOCK_WAIT_NOTICE: Duration = Duration::from_millis(100);

/// Times the wait for the migration lock: INFO once when a try finds it held by another writer
/// (another instance, or another writer in this process on `SQLite`), DEBUG with `waited_ms` when
/// it is taken.
pub(crate) struct LockWait {
    backend: &'static str,
    started: Instant,
    announced: bool,
}

impl LockWait {
    /// Starts timing before the first try.
    pub(crate) fn start(backend: DbBackend) -> Self {
        Self {
            backend: aster_forge_db::backend_name(backend),
            started: Instant::now(),
            announced: false,
        }
    }

    /// A try found the lock held: the first one is announced, at INFO, the others are not.
    pub(crate) fn held_elsewhere(&mut self) {
        if !self.announced {
            self.announced = true;
            aster_forge_logging::info!(
                backend = self.backend,
                "waiting for the migration lock held by another instance or another writer in this process"
            );
        }
    }

    /// The lock is taken.
    pub(crate) fn acquired(self) {
        aster_forge_logging::debug!(
            waited_ms = duration_to_u64_millis_saturating(self.started.elapsed()),
            contended = self.announced,
            "migration lock acquired"
        );
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "the migration lock's SQLite transaction begins with BEGIN IMMEDIATE directly; the \
              applied-migration table, not the commit acknowledgement, decides whether a migration ran"
)]
async fn run_transactional_migration<T, F>(
    database: &DatabaseConnection,
    operation: F,
) -> Result<T, MigrationLockError>
where
    F: for<'a> FnOnce(DatabaseExecutor<'a>) -> MigrationFuture<'a, T>,
{
    // `BEGIN IMMEDIATE` takes the write lock up front, so a second process waits (up to the
    // connection's busy timeout) instead of failing to upgrade a read lock halfway through.
    let transaction = database.begin_with_options(TransactionOptions {
        sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
        ..TransactionOptions::default()
    });
    // On `SQLite` the write lock is the migration lock; elsewhere the lock is already held.
    let transaction = if database.get_database_backend() == DbBackend::Sqlite {
        sqlite_write_lock(transaction).await
    } else {
        transaction.await
    };
    let transaction = transaction.map_err(|error| {
        let error = DriverError::new(DriverStage::Begin, error);
        // On `SQLite` the write lock is the migration lock: busy for the whole busy timeout
        // means another instance held it. `SQLite` reports no lock-specific error code of its
        // own here; this branch relies on sqlx/sea-orm classifying the exhausted `BEGIN
        // IMMEDIATE` busy wait as `LockTimeout`. Revisit it whenever that mapping changes.
        if database.get_database_backend() == DbBackend::Sqlite
            && error.kind() == Some(DatabaseErrorKind::LockTimeout)
        {
            MigrationLockError::Timeout
        } else {
            MigrationLockError::Database(error)
        }
    })?;
    let operation_result = operation((&transaction).into()).await;

    match operation_result {
        Ok(value) => {
            aster_forge_db::transaction::commit(transaction)
                .await
                .map_err(commit_failure)?;
            Ok(value)
        }
        Err(error) => rollback_preserving_error(transaction, error).await,
    }
}

/// Awaits `SQLite`'s `BEGIN IMMEDIATE`, the migration lock there, timing it with [`LockWait`]:
/// a `BEGIN` still running after [`SQLITE_LOCK_WAIT_NOTICE`] waits for another writer (another
/// instance, or another writer in this process).
async fn sqlite_write_lock<T, E>(begin: impl Future<Output = Result<T, E>>) -> Result<T, E> {
    let mut wait = LockWait::start(DbBackend::Sqlite);
    let mut begin = std::pin::pin!(begin);
    let result = if let Ok(result) = tokio::time::timeout(SQLITE_LOCK_WAIT_NOTICE, &mut begin).await
    {
        result
    } else {
        wait.held_elsewhere();
        begin.await
    };
    if result.is_ok() {
        wait.acquired();
    }
    result
}

async fn rollback_preserving_error<T>(
    transaction: DatabaseTransaction,
    error: DbErr,
) -> Result<T, MigrationLockError> {
    let backend = aster_forge_db::backend_name(transaction.get_database_backend());
    if let Err(rollback_error) = transaction.rollback().await {
        let rollback_error = DriverError::new(DriverStage::Rollback, rollback_error);
        aster_forge_logging::warn!(
            backend,
            rollback_error = &rollback_error as &dyn std::error::Error,
            "failed to rollback migration transaction after callback error"
        );
    }
    Err(MigrationLockError::Migration(DriverError::new(
        DriverStage::Operation,
        error,
    )))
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
    #[cfg(feature = "sqlite")]
    use aster_forge_db::ExecuteSql as _;
    use aster_forge_db::{DbError, DriverError, DriverStage};
    #[cfg(feature = "sqlite")]
    use sea_orm_migration::sea_orm::Database;
    use sea_orm_migration::sea_orm::DbErr;

    #[cfg(feature = "sqlite")]
    use super::with_migration_lock;
    use super::{
        MigrationLockError, MigrationLockOptions, MigrationLockOptionsProblem, stable_advisory_key,
    };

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
        let problem = |options: MigrationLockOptions| match options.validate() {
            Ok(()) => None,
            Err(MigrationLockError::InvalidOptions(problem)) => Some(problem),
            Err(error) => panic!("expected an options problem, got {error:?}"),
        };
        assert_eq!(
            MigrationLockOptions::new("a").lock_timeout_seconds(),
            300,
            "the default migration lock wait is 300 seconds"
        );
        assert_eq!(problem(MigrationLockOptions::new("a")), None);
        assert_eq!(problem(MigrationLockOptions::new("a".repeat(64))), None);
        for namespace in [String::new(), "a".repeat(65)] {
            assert_eq!(
                problem(MigrationLockOptions::new(namespace)),
                Some(MigrationLockOptionsProblem::NamespaceLength)
            );
        }
        assert_eq!(
            problem(MigrationLockOptions::new("bad\0name")),
            Some(MigrationLockOptionsProblem::NamespaceContainsNul)
        );
        assert_eq!(
            problem(MigrationLockOptions::new("a").with_lock_timeout_seconds(u64::MAX)),
            Some(MigrationLockOptionsProblem::LockTimeoutOutOfRange)
        );
        assert_eq!(
            MigrationLockError::InvalidOptions(MigrationLockOptionsProblem::NamespaceLength)
                .to_string(),
            "invalid migration lock options: the namespace must contain 1-64 bytes"
        );
    }

    /// Refused options never reach the database.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn invalid_options_fail_before_any_database_access() {
        let database = Database::connect("sqlite::memory:").await.unwrap();
        let error = with_migration_lock(
            &database,
            &MigrationLockOptions::new(""),
            |_| -> super::MigrationFuture<'_, ()> { unreachable!("the callback never runs") },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            MigrationLockError::InvalidOptions(MigrationLockOptionsProblem::NamespaceLength)
        ));
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite_callback_commits_on_success() {
        let database = Database::connect("sqlite::memory:").await.unwrap();
        with_migration_lock(
            &database,
            &MigrationLockOptions::new("sqlite-success"),
            |transaction| {
                Box::pin(async move {
                    transaction
                        .execute_sql("CREATE TABLE example (id INTEGER PRIMARY KEY)")
                        .await?;
                    Ok(())
                })
            },
        )
        .await
        .unwrap();

        database
            .execute_sql("INSERT INTO example (id) VALUES (1)")
            .await
            .unwrap();
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite_callback_error_rolls_back_and_is_preserved() {
        let database = Database::connect("sqlite::memory:").await.unwrap();
        let error = with_migration_lock(
            &database,
            &MigrationLockOptions::new("sqlite-error"),
            |transaction| {
                Box::pin(async move {
                    transaction
                        .execute_sql("CREATE TABLE rolled_back (id INTEGER PRIMARY KEY)")
                        .await?;
                    Err::<(), _>(DbErr::Custom("product migration failed".to_string()))
                })
            },
        )
        .await
        .unwrap_err();

        let MigrationLockError::Migration(driver) = &error else {
            panic!("expected the callback error, got {error:?}");
        };
        assert_eq!(
            driver.driver().to_string(),
            "Custom Error: product migration failed"
        );
        assert_eq!(error.to_string(), "the migration failed");
        assert!(
            database
                .execute_sql("INSERT INTO rolled_back (id) VALUES (1)")
                .await
                .is_err()
        );
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite_deferred_constraint_commit_failure_is_a_known_rollback() {
        use sea_orm_migration::sea_orm::{ConnectionTrait as _, Statement};

        let database = Database::connect("sqlite::memory:").await.unwrap();
        database
            .execute_sql(
                "PRAGMA foreign_keys = ON; \
                 CREATE TABLE parent (id INTEGER PRIMARY KEY); \
                 CREATE TABLE child (id INTEGER PRIMARY KEY, \
                     parent_id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);",
            )
            .await
            .unwrap();
        let error = with_migration_lock(
            &database,
            &MigrationLockOptions::new("sqlite-commit-rollback"),
            |transaction| {
                Box::pin(async move {
                    transaction
                        .execute_sql("INSERT INTO child (id, parent_id) VALUES (1, 999)")
                        .await?;
                    Ok(())
                })
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, MigrationLockError::CommitRolledBack(_)),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "committing the migration transaction failed; it did not commit"
        );
        let row = database
            .query_one_raw(Statement::from_string(
                sea_orm_migration::sea_orm::DbBackend::Sqlite,
                "SELECT COUNT(*) FROM child",
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.try_get_by_index::<i64>(0).unwrap(), 0);
    }

    #[test]
    fn commit_failures_are_classified_by_outcome() {
        let known = super::commit_failure(DbError::Driver(DriverError::new(
            DriverStage::Commit,
            DbErr::Custom("rolled back".to_owned()),
        )));
        assert!(
            matches!(known, MigrationLockError::CommitRolledBack(_)),
            "{known:?}"
        );
        assert_eq!(
            known.to_string(),
            "committing the migration transaction failed; it did not commit"
        );

        let lost = super::commit_failure(DbError::CommitOutcomeUnknown(DriverError::new(
            DriverStage::Commit,
            DbErr::Custom("connection lost".to_owned()),
        )));
        assert!(
            matches!(lost, MigrationLockError::CommitOutcomeUnknown(_)),
            "{lost:?}"
        );
        assert_eq!(
            lost.to_string(),
            "the migration transaction commit outcome is unknown: it may have committed; \
             restart and check the migration history"
        );

        let never_sent = super::commit_failure(DbError::Driver(DriverError::new(
            DriverStage::Commit,
            DbErr::Conn(sea_orm_migration::sea_orm::RuntimeErr::Internal(
                "probe lost".to_owned(),
            )),
        )));
        assert!(
            matches!(never_sent, MigrationLockError::CommitRolledBack(_)),
            "{never_sent:?}"
        );
    }

    #[test]
    fn lock_wait_announces_contention_once_with_neutral_wording() {
        use aster_forge_logging::Level;
        use aster_forge_logging::test_support::CapturedLogs;

        let logs = CapturedLogs::new();
        logs.capture(|| {
            let mut wait = super::LockWait::start(super::DbBackend::Sqlite);
            wait.held_elsewhere();
            wait.held_elsewhere();
        });
        let events = logs.events();
        assert_eq!(events.len(), 1, "{}", logs.text());
        let event = events.first().expect("one lock wait event");
        assert_eq!(event.level, Level::Info, "{}", logs.text());
        assert_eq!(
            event.message,
            "waiting for the migration lock held by another instance or another writer in this process"
        );
        assert_eq!(event.field("backend"), Some("sqlite"));
    }
}
