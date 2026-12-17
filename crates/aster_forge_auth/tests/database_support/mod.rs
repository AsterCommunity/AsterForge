//! The backends the tests of auth's Forge-owned tables (MFA, verification tokens) run on: one
//! empty `aster_forge_test::database::TestDatabase` per call, a file-backed `SQLite` database or
//! one database on the shared `PostgreSQL` and `MySQL` test containers (feature
//! `database-container-tests`).

use aster_forge_db_migration::MigrationLockOptions;
use aster_forge_test::database::TestDatabase;
use sea_orm::DatabaseConnection;
use sea_orm_migration::{MigrationTrait, MigratorTrait};

// The unit tests' macro, one file for both.
#[path = "../../src/testing/backend_tests.rs"]
mod backend_tests;
pub(crate) use backend_tests::backend_tests;

/// The backends a scenario runs on.
#[derive(Clone, Copy, Debug)]
pub enum Backend {
    Sqlite,
    #[cfg(feature = "database-container-tests")]
    Postgres,
    #[cfg(feature = "database-container-tests")]
    MySql,
}

impl Backend {
    /// An empty database on this backend and its main pool ([`TestDatabase::connect`]). Close
    /// the pool (and any other) before [`TestDatabase::cleanup`] drops the database.
    pub async fn open(self) -> (TestDatabase, DatabaseConnection) {
        let database = match self {
            Self::Sqlite => TestDatabase::sqlite("auth-tables"),
            #[cfg(feature = "database-container-tests")]
            Self::Postgres => TestDatabase::postgres(suite(), "auth").await,
            #[cfg(feature = "database-container-tests")]
            Self::MySql => TestDatabase::mysql(suite(), "auth").await,
        };
        let db = database.connect().await;
        (database, db)
    }
}

#[cfg(feature = "database-container-tests")]
fn suite() -> &'static aster_forge_test::suite::TestContainerSuite {
    static SUITE: std::sync::OnceLock<aster_forge_test::suite::TestContainerSuite> =
        std::sync::OnceLock::new();
    SUITE.get_or_init(|| aster_forge_test::suite::TestContainerSuite::new("aster-forge-auth"))
}

/// `n` independent connections to the same database, each a pool of exactly one connection,
/// for transactions that really race; a test observes a contender's lock wait through its
/// session (`aster_forge_db::testing::lock_wait::Session::of`). On `SQLite` they are separate
/// connections to one file, opened by Forge's own opener as two product processes would open it
/// (WAL, busy timeout, foreign keys): writers contend for the file lock, and a loser that waited
/// the whole busy timeout fails with `SQLITE_BUSY`.
pub async fn independent_connections(database: &TestDatabase, n: usize) -> Vec<DatabaseConnection> {
    let config = aster_forge_db::DatabaseConfigInput {
        pool_size: 1,
        ..Default::default()
    }
    .resolve(database.url())
    .expect("the test database's URL");
    let mut connections = Vec::with_capacity(n);
    for _ in 0..n {
        let opened = config.opener().open().await.expect("another connection");
        connections.push(opened.writer().clone());
    }
    connections
}

/// A product without migrations of its own.
pub struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// The migration lock of one run, its own: `MySQL`'s lock (`GET_LOCK`) is one per server, so a
/// shared name would make the cases' migrations, each on its own database, wait for each other.
pub fn lock() -> MigrationLockOptions {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let run = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    MigrationLockOptions::new(format!(
        "aster-forge-auth-test-{}-{run}",
        std::process::id()
    ))
}
