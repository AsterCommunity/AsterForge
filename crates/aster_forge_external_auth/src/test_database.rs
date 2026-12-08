//! Test support: the backends the external auth table tests run on (one empty
//! `aster_forge_test::database::TestDatabase` per call, a file-backed `SQLite` database or one
//! database on the shared `PostgreSQL` and `MySQL` test containers with
//! `database-container-tests`), the migrated stores, and hand-set clocks.

use std::sync::Arc;

use aster_forge_db::schema::{ForgeReady, ForgeStore as _};
use aster_forge_db_migration::{
    ForgeMigrations, ForgeMigrationsError, MigrationLockOptions, run_product_migrations,
};
use aster_forge_test::database::TestDatabase;
use aster_forge_utils::time::TimeSource;
use chrono::{DateTime, Utc};
use sea_orm::{ConnectOptions, Database, DatabaseBackend, DatabaseConnection};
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

impl Backend {
    /// An empty database on this backend and its main pool ([`TestDatabase::connect`]). Close
    /// the pool (and any other) before [`TestDatabase::cleanup`] drops the database.
    /// On `SQLite` the pool is a single connection, as the stores' writer pool is in a product.
    pub(crate) async fn open(self) -> (TestDatabase, DatabaseConnection) {
        let database = match self {
            Self::Sqlite => TestDatabase::sqlite("external-auth-tables"),
            #[cfg(feature = "database-container-tests")]
            Self::Postgres => TestDatabase::postgres(suite(), "external").await,
            #[cfg(feature = "database-container-tests")]
            Self::MySql => TestDatabase::mysql(suite(), "external").await,
        };
        let db = database.connect().await;
        (database, db)
    }
}

#[cfg(feature = "database-container-tests")]
fn suite() -> &'static aster_forge_test::suite::TestContainerSuite {
    static SUITE: std::sync::OnceLock<aster_forge_test::suite::TestContainerSuite> =
        std::sync::OnceLock::new();
    SUITE.get_or_init(|| {
        aster_forge_test::suite::TestContainerSuite::new("aster-forge-external-auth")
    })
}

/// `n` connections for transactions that race. On `PostgreSQL` and `MySQL` they are
/// [`independent_connections`], so the transactions really run at once and wait on row locks,
/// and a test observes a contender's wait through its session
/// (`aster_forge_db::lock_wait::Session::of`). On `SQLite` they share `db`, the one-connection
/// writer pool, as the stores' writer does in a product, so the transactions run one after
/// another.
pub(crate) async fn racing_connections(
    database: &TestDatabase,
    db: &DatabaseConnection,
    n: usize,
) -> Vec<DatabaseConnection> {
    if db.get_database_backend() != DatabaseBackend::Sqlite {
        return independent_connections(database, n).await;
    }
    let mut connections = Vec::with_capacity(n);
    for _ in 0..n {
        db.ping().await.expect("the shared writer pool");
        connections.push(db.clone());
    }
    connections
}

/// `n` independent pools of exactly one connection each on `database`: on `SQLite` each is its
/// own writer pool on the same file, as two product processes would open it.
pub(crate) async fn independent_connections(
    database: &TestDatabase,
    n: usize,
) -> Vec<DatabaseConnection> {
    let mut connections = Vec::with_capacity(n);
    for _ in 0..n {
        let mut options = ConnectOptions::new(database.url());
        options.max_connections(1);
        connections.push(
            Database::connect(options)
                .await
                .expect("a one-connection pool"),
        );
    }
    connections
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

/// The product startup with the external auth domain extended, its stores reading `clock`.
pub(crate) async fn migrate(
    db: &DatabaseConnection,
    clock: Arc<dyn TimeSource>,
) -> Result<ForgeReady, ForgeMigrationsError> {
    run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new().extend(crate::migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(clock),
    )
    .await
}

/// Both stores over a migrated database, reading `clock` (each call migrates again, which finds
/// nothing to run, so a test can have stores on several clocks).
pub(crate) async fn stores(
    db: &DatabaseConnection,
    clock: Arc<dyn TimeSource>,
) -> (ExternalIdentityStore, ExternalAuthFlowStore) {
    let ready = migrate(db, clock).await.expect("migrate");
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

impl TimeSource for SecondsClock {
    #[expect(
        clippy::disallowed_methods,
        reason = "a test time source that delegates to ManualClock"
    )]
    fn now(&self) -> DateTime<Utc> {
        self.0.now()
    }
}
