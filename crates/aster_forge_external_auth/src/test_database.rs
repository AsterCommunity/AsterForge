//! Test support: empty databases for the external auth tables, one per call (a file-backed
//! `SQLite` database, or one database on the shared `PostgreSQL` and `MySQL` test containers with
//! `database-container-tests`), the migrated stores, and hand-set clocks.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use aster_forge_db::schema::{ForgeReady, ForgeStore as _};
use aster_forge_db_migration::{
    ForgeMigrations, ForgeMigrationsError, MigrationLockOptions, run_product_migrations,
};
use aster_forge_test::temp::{TestTempDir, sqlite_database_url};
use aster_forge_utils::time::Clock;
use chrono::{DateTime, Utc};
use sea_orm::{
    ConnectOptions, ConnectionTrait as _, Database, DatabaseBackend, DatabaseConnection, Statement,
};
use sea_orm_migration::{MigrationTrait, MigratorTrait};

use crate::ExternalIdentityStore;
use crate::store::ExternalAuthFlowStore;

/// The backends a scenario runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Backend {
    Sqlite,
    #[cfg(feature = "database-container-tests")]
    Postgres,
    #[cfg(feature = "database-container-tests")]
    MySql,
}

/// One empty database and the handle that drops it.
pub(crate) struct TestDatabase {
    pub(crate) db: DatabaseConnection,
    owner: Owner,
}

enum Owner {
    Sqlite(TestTempDir),
    #[cfg(feature = "database-container-tests")]
    Postgres(
        aster_forge_test::postgres::PostgresTestContainer,
        aster_forge_test::postgres::PostgresTestDatabase,
    ),
    #[cfg(feature = "database-container-tests")]
    MySql(aster_forge_test::mysql::MysqlTestContainer, String),
}

#[cfg(feature = "database-container-tests")]
fn suite() -> &'static aster_forge_test::suite::TestContainerSuite {
    static SUITE: std::sync::OnceLock<aster_forge_test::suite::TestContainerSuite> =
        std::sync::OnceLock::new();
    SUITE.get_or_init(|| {
        aster_forge_test::suite::TestContainerSuite::new("aster-forge-external-auth")
    })
}

#[cfg(feature = "database-container-tests")]
fn unique(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
}

fn sqlite_options(directory: &TestTempDir) -> ConnectOptions {
    // One connection per pool: the store's writer pool on `SQLite` is a single connection.
    let mut options = ConnectOptions::new(sqlite_database_url(directory.join("external.db")));
    options.max_connections(1);
    options
}

/// How long a writer of [`TestDatabase::impatient_sqlite_pool`] waits for `SQLite`'s writer lock.
pub(crate) const IMPATIENT_BUSY_TIMEOUT: Duration = Duration::from_millis(100);

impl TestDatabase {
    pub(crate) async fn new(backend: Backend) -> Self {
        match backend {
            Backend::Sqlite => {
                let directory = TestTempDir::new("external-auth-tables");
                let db = Database::connect(sqlite_options(&directory))
                    .await
                    .expect("sqlite");
                Self {
                    db,
                    owner: Owner::Sqlite(directory),
                }
            }
            #[cfg(feature = "database-container-tests")]
            Backend::Postgres => {
                let container =
                    aster_forge_test::postgres::PostgresTestContainer::start(suite()).await;
                let database = container.create_database(&unique("external")).await;
                let db = database.connect().await;
                Self {
                    db,
                    owner: Owner::Postgres(container, database),
                }
            }
            #[cfg(feature = "database-container-tests")]
            Backend::MySql => {
                let container = aster_forge_test::mysql::MysqlTestContainer::start(suite()).await;
                let name = unique("external");
                container.remember_resource(&name);
                let root = Database::connect(container.root_url())
                    .await
                    .expect("mysql root");
                root.execute_unprepared(&format!("CREATE DATABASE `{name}`"))
                    .await
                    .expect("create database");
                root.close().await.expect("close root");
                let db = Database::connect(container.database_url(&name))
                    .await
                    .expect("mysql");
                Self {
                    db,
                    owner: Owner::MySql(container, name),
                }
            }
        }
    }

    pub(crate) fn backend(&self) -> DatabaseBackend {
        self.db.get_database_backend()
    }

    /// `n` connections for transactions that race. On `PostgreSQL` and `MySQL` they are
    /// independent pools, so the transactions really run at once and wait on row locks. On
    /// `SQLite` they share the one-connection writer pool, as the stores' writer does in a
    /// product, so the transactions run one after another.
    pub(crate) async fn racing_connections(&self, n: usize) -> Vec<DatabaseConnection> {
        let mut connections = Vec::with_capacity(n);
        for _ in 0..n {
            connections.push(match &self.owner {
                Owner::Sqlite(_) => {
                    self.db.ping().await.expect("the shared writer pool");
                    self.db.clone()
                }
                #[cfg(feature = "database-container-tests")]
                Owner::Postgres(_, database) => database.connect().await,
                #[cfg(feature = "database-container-tests")]
                Owner::MySql(container, name) => Database::connect(container.database_url(name))
                    .await
                    .expect("another mysql connection"),
            });
        }
        connections
    }

    /// `n` independent pools on this database: on `SQLite` each is its own one-connection writer
    /// pool on the same file, as two product processes would open it; on `PostgreSQL` and
    /// `MySQL` the same as [`Self::racing_connections`].
    pub(crate) async fn independent_connections(&self, n: usize) -> Vec<DatabaseConnection> {
        match &self.owner {
            Owner::Sqlite(directory) => {
                let mut connections = Vec::with_capacity(n);
                for _ in 0..n {
                    connections.push(
                        Database::connect(sqlite_options(directory))
                            .await
                            .expect("another sqlite pool"),
                    );
                }
                connections
            }
            #[cfg(feature = "database-container-tests")]
            _ => self.racing_connections(n).await,
        }
    }

    /// Another one-connection writer pool on this `SQLite` file, like
    /// [`Self::independent_connections`], whose busy timeout is [`IMPATIENT_BUSY_TIMEOUT`]: a
    /// transaction that meets a held writer lock fails with a lock timeout soon instead of waiting,
    /// so a test sees where it contends without a sleep. Only on `SQLite`.
    pub(crate) async fn impatient_sqlite_pool(&self) -> DatabaseConnection {
        match &self.owner {
            Owner::Sqlite(directory) => {
                let mut options = sqlite_options(directory);
                options
                    .map_sqlx_sqlite_opts(|options| options.busy_timeout(IMPATIENT_BUSY_TIMEOUT));
                Database::connect(options)
                    .await
                    .expect("an impatient sqlite pool")
            }
            #[cfg(feature = "database-container-tests")]
            _ => panic!("an impatient writer pool exists only on SQLite"),
        }
    }

    /// The sessions of this database waiting for a row lock right now (`pg_stat_activity` on
    /// `PostgreSQL`, `performance_schema.data_lock_waits` on `MySQL`). `SQLite` has no row locks.
    pub(crate) async fn lock_waiters(&self) -> i64 {
        let query = match self.backend() {
            DatabaseBackend::Postgres => {
                "SELECT COUNT(*) FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock'"
            }
            DatabaseBackend::MySql => {
                "SELECT COUNT(*) FROM performance_schema.data_lock_waits w \
                 JOIN performance_schema.data_locks l \
                 ON l.ENGINE_LOCK_ID = w.REQUESTING_ENGINE_LOCK_ID \
                 WHERE l.OBJECT_SCHEMA = DATABASE()"
            }
            other => panic!("no lock-wait view for {other:?}"),
        };
        self.db
            .query_one_raw(Statement::from_string(self.backend(), query))
            .await
            .expect("lock-wait view")
            .expect("one row")
            .try_get_by_index(0)
            .expect("count")
    }

    /// Returns once another session waits for a row lock; panics if `finished` turns true first
    /// or nobody ever waits. Only on `PostgreSQL` and `MySQL`.
    pub(crate) async fn wait_for_lock_waiter(&self, finished: impl Fn() -> bool) {
        for _ in 0..3_000 {
            if self.lock_waiters().await > 0 {
                return;
            }
            assert!(
                !finished(),
                "the contender finished without waiting for the lock"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the contender never waited for the row lock");
    }

    pub(crate) async fn cleanup(self) {
        self.db.close().await.expect("close");
        match self.owner {
            Owner::Sqlite(directory) => drop(directory),
            #[cfg(feature = "database-container-tests")]
            Owner::Postgres(_container, database) => database.cleanup().await,
            #[cfg(feature = "database-container-tests")]
            Owner::MySql(container, name) => {
                let root = Database::connect(container.root_url())
                    .await
                    .expect("mysql root");
                root.execute_unprepared(&format!("DROP DATABASE IF EXISTS `{name}`"))
                    .await
                    .expect("drop database");
                root.close().await.expect("close root");
                container.forget_resource(&name);
            }
        }
    }
}

/// A product without migrations of its own.
pub(crate) struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

pub(crate) fn lock() -> MigrationLockOptions {
    MigrationLockOptions::new("aster-forge-external-auth-test")
}

/// The product startup with the external auth domain extended.
pub(crate) async fn migrate(db: &DatabaseConnection) -> Result<ForgeReady, ForgeMigrationsError> {
    run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new().extend(crate::migrations()),
        &lock(),
    )
    .await
}

/// Both stores over a migrated database, reading `clock` (each call migrates again, which finds
/// nothing to run, so a test can have stores on several clocks).
pub(crate) async fn stores(
    db: &DatabaseConnection,
    clock: Arc<dyn Clock>,
) -> (ExternalIdentityStore, ExternalAuthFlowStore) {
    let ready = migrate(db).await.expect("migrate").with_clock(clock);
    (
        ExternalIdentityStore::connect(&ready).expect("identity store"),
        ExternalAuthFlowStore::connect(&ready).expect("flow store"),
    )
}

/// `seconds` since the Unix epoch, which every test time here is.
fn unix(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).unwrap_or(DateTime::<Utc>::MIN_UTC)
}

/// A clock set by hand in whole Unix seconds, over utils' `ManualClock` (#219): the tests count
/// seconds, the stores read microseconds.
pub(crate) struct SecondsClock(aster_forge_utils::time::ManualClock);

impl SecondsClock {
    pub(crate) fn at(seconds: i64) -> Arc<Self> {
        Arc::new(Self(aster_forge_utils::time::ManualClock::new(unix(
            seconds,
        ))))
    }

    pub(crate) fn set(&self, seconds: i64) {
        self.0.set(unix(seconds));
    }

    /// Moves the clock by `micros` microseconds, backwards for a negative value.
    pub(crate) fn advance_micros(&self, micros: i64) {
        self.0.advance(chrono::TimeDelta::microseconds(micros));
    }
}

impl Clock for SecondsClock {
    fn now(&self) -> DateTime<Utc> {
        self.0.now()
    }
}

/// A clock for lock-wait tests, on the one `Clock` trait (#219): it reads `while_held` until
/// [`Self::release`] and `after` (whole Unix seconds) from then on, so a stored time shows which
/// side of the lock it was read on, and it counts reads made before the release.
pub(crate) struct LockAwareClock {
    while_held: i64,
    after: i64,
    held: AtomicBool,
    reads_while_held: AtomicUsize,
}

impl LockAwareClock {
    pub(crate) fn new(while_held: i64, after: i64) -> Arc<Self> {
        Arc::new(Self {
            while_held,
            after,
            held: AtomicBool::new(true),
            reads_while_held: AtomicUsize::new(0),
        })
    }

    pub(crate) fn release(&self) {
        self.held.store(false, Ordering::SeqCst);
    }

    pub(crate) fn reads_while_held(&self) -> usize {
        self.reads_while_held.load(Ordering::SeqCst)
    }
}

impl Clock for LockAwareClock {
    fn now(&self) -> DateTime<Utc> {
        unix(if self.held.load(Ordering::SeqCst) {
            self.reads_while_held.fetch_add(1, Ordering::SeqCst);
            self.while_held
        } else {
            self.after
        })
    }
}
