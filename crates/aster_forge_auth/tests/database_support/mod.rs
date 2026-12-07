//! The backends the tests of auth's Forge-owned tables (MFA, verification tokens) run on: one
//! empty `aster_forge_test::database::TestDatabase` per call, a file-backed `SQLite` database or
//! one database on the shared `PostgreSQL` and `MySQL` test containers (feature
//! `database-container-tests`).

use aster_forge_db_migration::MigrationLockOptions;
use aster_forge_test::database::TestDatabase;
use sea_orm::{ConnectOptions, Database, DatabaseConnection};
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

impl Backend {
    /// An empty database on this backend. Close its pools before
    /// [`TestDatabase::cleanup`] drops it.
    #[cfg_attr(
        not(feature = "database-container-tests"),
        expect(
            clippy::unused_async,
            reason = "only the container backends await their setup"
        )
    )]
    pub async fn database(self) -> TestDatabase {
        match self {
            Self::Sqlite => TestDatabase::sqlite("auth-tables"),
            #[cfg(feature = "database-container-tests")]
            Self::Postgres => TestDatabase::postgres(suite(), "auth").await,
            #[cfg(feature = "database-container-tests")]
            Self::MySql => TestDatabase::mysql(suite(), "auth").await,
        }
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
/// session (`aster_forge_db::lock_wait::Session::of`). On `SQLite` they are separate
/// connections to one file: writers then contend for the file lock, and a loser may fail with
/// `SQLITE_BUSY` instead of waiting.
pub async fn independent_connections(database: &TestDatabase, n: usize) -> Vec<DatabaseConnection> {
    let mut connections = Vec::with_capacity(n);
    for _ in 0..n {
        let mut options = ConnectOptions::new(database.url());
        options.max_connections(1);
        connections.push(
            Database::connect(options)
                .await
                .expect("another connection"),
        );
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

pub fn lock() -> MigrationLockOptions {
    MigrationLockOptions::new("aster-forge-auth-test")
}
