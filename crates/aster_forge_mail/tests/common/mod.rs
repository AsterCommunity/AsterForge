//! The backends the mail outbox table tests run on: one empty
//! `aster_forge_test::database::TestDatabase` per call, a file-backed `SQLite` database or one
//! database on the shared `PostgreSQL` and `MySQL` test containers (feature
//! `database-container-tests`).

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use aster_forge_db::schema::ForgeReady;
use aster_forge_db_migration::ForgeMigrationsError;
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use aster_forge_mail::MailOutboxWake;
use aster_forge_tasks::TaskWakeup;
use aster_forge_test::database::TestDatabase;
use chrono::{DateTime, TimeZone, Utc};
use sea_orm::{ConnectOptions, Database, DatabaseConnection};
use sea_orm_migration::{MigrationTrait, MigratorTrait};

/// A wake no dispatcher listens to: for creates whose test asserts rows, not wakes.
pub fn wake() -> MailOutboxWake {
    MailOutboxWake::new(TaskWakeup::default())
}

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
            Self::Sqlite => TestDatabase::sqlite("mail-outbox-table"),
            #[cfg(feature = "database-container-tests")]
            Self::Postgres => TestDatabase::postgres(suite(), "mail").await,
            #[cfg(feature = "database-container-tests")]
            Self::MySql => TestDatabase::mysql(suite(), "mail").await,
        };
        let db = database.connect().await;
        (database, db)
    }
}

#[cfg(feature = "database-container-tests")]
fn suite() -> &'static aster_forge_test::suite::TestContainerSuite {
    static SUITE: std::sync::OnceLock<aster_forge_test::suite::TestContainerSuite> =
        std::sync::OnceLock::new();
    SUITE.get_or_init(|| aster_forge_test::suite::TestContainerSuite::new("aster-forge-mail"))
}

/// A second, independent connection to the same database: a pool of exactly one
/// connection, so session state (`SET`, `PRAGMA`, `LOCK TABLES`, an open `BEGIN`) applies to
/// every later statement on it.
pub async fn second_connection(database: &TestDatabase) -> DatabaseConnection {
    let mut options = ConnectOptions::new(database.url());
    options.max_connections(1).min_connections(1);
    Database::connect(options).await.expect("second connection")
}

/// A product without migrations of its own.
pub struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

pub fn lock() -> MigrationLockOptions {
    MigrationLockOptions::new("aster-forge-mail-test")
}

/// The product startup with the mail domain extended, its stores reading `clock`.
pub async fn migrate_mail(
    db: &DatabaseConnection,
    clock: aster_forge_db::clock::Clock,
) -> Result<ForgeReady, ForgeMigrationsError> {
    run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new().extend(aster_forge_mail::migrations()),
        &lock(),
        clock,
    )
    .await
}

/// `1_780_000_000 + seconds` seconds plus `micros` microseconds, UTC.
pub fn at(seconds: i64, micros: u32) -> DateTime<Utc> {
    Utc.timestamp_opt(1_780_000_000 + seconds, micros * 1_000)
        .single()
        .expect("timestamp")
}
