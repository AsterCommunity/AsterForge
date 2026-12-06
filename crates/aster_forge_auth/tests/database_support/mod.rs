//! Empty databases for the tests of auth's Forge-owned tables (MFA, verification tokens), one per
//! call: a file-backed `SQLite` database, or one database on the shared `PostgreSQL` and `MySQL`
//! test containers (feature `database-container-tests`). [`TestDatabase::cleanup`] drops it.

use aster_forge_db_migration::MigrationLockOptions;
use aster_forge_test::temp::{TestTempDir, sqlite_database_url};
#[cfg(feature = "database-container-tests")]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[cfg(feature = "database-container-tests")]
use aster_forge_utils::time::Clock;
#[cfg(feature = "database-container-tests")]
use chrono::{DateTime, Utc};
use sea_orm::{ConnectOptions, Database, DatabaseBackend, DatabaseConnection};
#[cfg(feature = "database-container-tests")]
use sea_orm::{ConnectionTrait as _, Statement};
use sea_orm_migration::{MigrationTrait, MigratorTrait};

/// The backends a scenario runs on.
#[derive(Clone, Copy, Debug)]
pub enum Backend {
    Sqlite,
    #[cfg(feature = "database-container-tests")]
    Postgres,
    #[cfg(feature = "database-container-tests")]
    MySql,
}

/// One empty database and the handle that drops it.
pub struct TestDatabase {
    pub db: DatabaseConnection,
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
    SUITE.get_or_init(|| aster_forge_test::suite::TestContainerSuite::new("aster-forge-auth"))
}

#[cfg(feature = "database-container-tests")]
fn unique(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
}

impl TestDatabase {
    pub async fn new(backend: Backend) -> Self {
        match backend {
            Backend::Sqlite => {
                let directory = TestTempDir::new("auth-tables");
                // One connection, so every statement sees one database file.
                let mut options =
                    ConnectOptions::new(sqlite_database_url(directory.join("auth.db")));
                options.max_connections(1);
                let db = Database::connect(options).await.expect("sqlite");
                Self {
                    db,
                    owner: Owner::Sqlite(directory),
                }
            }
            #[cfg(feature = "database-container-tests")]
            Backend::Postgres => {
                let container =
                    aster_forge_test::postgres::PostgresTestContainer::start(suite()).await;
                let database = container.create_database(&unique("auth")).await;
                let db = database.connect().await;
                Self {
                    db,
                    owner: Owner::Postgres(container, database),
                }
            }
            #[cfg(feature = "database-container-tests")]
            Backend::MySql => {
                use sea_orm::ConnectionTrait;
                let container = aster_forge_test::mysql::MysqlTestContainer::start(suite()).await;
                let name = unique("auth");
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

    /// `n` independent connections to the same database, one pool each, for transactions that
    /// really race. On `SQLite` they are separate connections to one file: writers then contend
    /// for the file lock, and a loser may fail with `SQLITE_BUSY` instead of waiting.
    pub async fn independent_connections(&self, n: usize) -> Vec<DatabaseConnection> {
        let mut connections = Vec::with_capacity(n);
        for _ in 0..n {
            connections.push(match &self.owner {
                Owner::Sqlite(directory) => {
                    let mut options =
                        ConnectOptions::new(sqlite_database_url(directory.join("auth.db")));
                    options.max_connections(1);
                    Database::connect(options)
                        .await
                        .expect("another sqlite connection")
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

    pub fn backend(&self) -> DatabaseBackend {
        self.db.get_database_backend()
    }

    /// The sessions of this database waiting for a row lock right now, from the backend's
    /// lock-wait view (`pg_stat_activity` on `PostgreSQL`, `performance_schema.data_lock_waits` on
    /// `MySQL`). `SQLite` has no row locks and no such view: it serializes writers on the
    /// database lock, so a test there has nothing to observe and must not call this.
    #[cfg(feature = "database-container-tests")]
    pub async fn lock_waiters(&self) -> i64 {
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

    pub async fn cleanup(self) {
        self.db.close().await.expect("close");
        match self.owner {
            Owner::Sqlite(directory) => drop(directory),
            #[cfg(feature = "database-container-tests")]
            Owner::Postgres(_container, database) => database.cleanup().await,
            #[cfg(feature = "database-container-tests")]
            Owner::MySql(container, name) => {
                use sea_orm::ConnectionTrait;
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
pub struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

pub fn lock() -> MigrationLockOptions {
    MigrationLockOptions::new("aster-forge-auth-test")
}

/// A store clock for lock-wait tests, on the one `Clock` trait (#219): it reads `while_held`
/// until [`Self::release`] and `after` (whole Unix seconds) from then on, so the time a store
/// records shows which side of the lock it read the clock on. It counts reads made before the
/// release (a store that reads after its lock makes none while another transaction holds the
/// lock).
#[cfg(feature = "database-container-tests")]
pub struct LockAwareClock {
    while_held: i64,
    after: i64,
    held: AtomicBool,
    reads_while_held: AtomicUsize,
}

#[cfg(feature = "database-container-tests")]
impl LockAwareClock {
    pub fn new(while_held: i64, after: i64) -> Self {
        Self {
            while_held,
            after,
            held: AtomicBool::new(true),
            reads_while_held: AtomicUsize::new(0),
        }
    }

    /// The lock is released: reads return `after` from now on.
    pub fn release(&self) {
        self.held.store(false, Ordering::SeqCst);
    }

    pub fn reads_while_held(&self) -> usize {
        self.reads_while_held.load(Ordering::SeqCst)
    }
}

#[cfg(feature = "database-container-tests")]
impl Clock for LockAwareClock {
    fn now(&self) -> DateTime<Utc> {
        let seconds = if self.held.load(Ordering::SeqCst) {
            self.reads_while_held.fetch_add(1, Ordering::SeqCst);
            self.while_held
        } else {
            self.after
        };
        DateTime::from_timestamp(seconds, 0).unwrap_or(DateTime::<Utc>::MIN_UTC)
    }
}
