//! Test support: empty databases for the external auth tables, one per call (a file-backed
//! `SQLite` database, or one database on the shared `PostgreSQL` and `MySQL` test containers with
//! `database-container-tests`), the migrated stores, and hand-set clocks.

use std::sync::Arc;

use aster_forge_db::schema::{ForgeReady, ForgeStore as _};
use aster_forge_db_migration::{
    ForgeMigrations, ForgeMigrationsError, MigrationLockOptions, run_product_migrations,
};
use aster_forge_test::temp::{TestTempDir, sqlite_database_url};
use aster_forge_utils::time::Clock;
use chrono::{DateTime, Utc};
#[cfg(feature = "database-container-tests")]
use sea_orm::ConnectionTrait as _;
use sea_orm::{ConnectOptions, Database, DatabaseConnection};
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

/// A pool of exactly one connection to a container database.
#[cfg(feature = "database-container-tests")]
async fn one_connection(url: &str) -> DatabaseConnection {
    let mut options = ConnectOptions::new(url);
    options.max_connections(1);
    Database::connect(options)
        .await
        .expect("a one-connection pool")
}

fn sqlite_options(directory: &TestTempDir) -> ConnectOptions {
    // One connection per pool: the store's writer pool on `SQLite` is a single connection.
    let mut options = ConnectOptions::new(sqlite_database_url(directory.join("external.db")));
    options.max_connections(1);
    options
}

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

    /// `n` connections for transactions that race. On `PostgreSQL` and `MySQL` they are
    /// independent pools of exactly one connection each, so the transactions really run at once
    /// and wait on row locks, and a test observes a contender's wait through its session
    /// (`aster_forge_db::lock_wait::Session::of`). On `SQLite` they share the one-connection
    /// writer pool, as the stores' writer does in a product, so the transactions run one after
    /// another.
    pub(crate) async fn racing_connections(&self, n: usize) -> Vec<DatabaseConnection> {
        let mut connections = Vec::with_capacity(n);
        for _ in 0..n {
            connections.push(match &self.owner {
                Owner::Sqlite(_) => {
                    self.db.ping().await.expect("the shared writer pool");
                    self.db.clone()
                }
                #[cfg(feature = "database-container-tests")]
                Owner::Postgres(_, database) => one_connection(database.url()).await,
                #[cfg(feature = "database-container-tests")]
                Owner::MySql(container, name) => {
                    one_connection(&container.database_url(name)).await
                }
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
