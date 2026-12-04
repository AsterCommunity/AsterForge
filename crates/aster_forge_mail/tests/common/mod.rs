//! Empty databases for the mail outbox table tests, one per call: a file-backed `SQLite` database, or
//! one database on the shared `PostgreSQL` and `MySQL` test containers (feature
//! `database-container-tests`). [`TestDatabase::cleanup`] drops it.

use aster_forge_db::schema::ForgeReady;
use aster_forge_db_migration::ForgeMigrationsError;
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use aster_forge_test::temp::{TestTempDir, sqlite_database_url};
use chrono::{DateTime, TimeZone, Utc};
#[cfg(feature = "database-container-tests")]
use sea_orm::ConnectionTrait;
use sea_orm::{ConnectOptions, Database, DatabaseBackend, DatabaseConnection};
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
    SUITE.get_or_init(|| aster_forge_test::suite::TestContainerSuite::new("aster-forge-mail"))
}

#[cfg(feature = "database-container-tests")]
fn unique(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
}

impl TestDatabase {
    pub async fn new(backend: Backend) -> Self {
        match backend {
            Backend::Sqlite => {
                let directory = TestTempDir::new("mail-outbox-table");
                // One connection, so every statement sees one database file.
                let mut options =
                    ConnectOptions::new(sqlite_database_url(directory.join("mail.db")));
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
                let database = container.create_database(&unique("mail")).await;
                let db = database.connect().await;
                Self {
                    db,
                    owner: Owner::Postgres(container, database),
                }
            }
            #[cfg(feature = "database-container-tests")]
            Backend::MySql => {
                let container = aster_forge_test::mysql::MysqlTestContainer::start(suite()).await;
                let name = unique("mail");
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

    /// A second, independent connection to the same database: a pool of exactly one
    /// connection, so session state (`SET`, `PRAGMA`, `LOCK TABLES`, an open `BEGIN`) applies to
    /// every later statement on it.
    pub async fn second_connection(&self) -> DatabaseConnection {
        let url = match &self.owner {
            Owner::Sqlite(directory) => sqlite_database_url(directory.join("mail.db")),
            #[cfg(feature = "database-container-tests")]
            Owner::Postgres(_, database) => database.url().to_owned(),
            #[cfg(feature = "database-container-tests")]
            Owner::MySql(container, name) => container.database_url(name),
        };
        let mut options = ConnectOptions::new(url);
        options.max_connections(1).min_connections(1);
        Database::connect(options).await.expect("second connection")
    }

    pub fn backend(&self) -> DatabaseBackend {
        sea_orm::ConnectionTrait::get_database_backend(&self.db)
    }

    pub async fn cleanup(self) {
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
pub struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

pub fn lock() -> MigrationLockOptions {
    MigrationLockOptions::new("aster-forge-mail-test")
}

/// The product startup with the mail domain extended.
pub async fn migrate_mail(db: &DatabaseConnection) -> Result<ForgeReady, ForgeMigrationsError> {
    run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new().extend(aster_forge_mail::migrations()),
        &lock(),
    )
    .await
}

/// `1_780_000_000 + seconds` seconds plus `micros` microseconds, UTC.
pub fn at(seconds: i64, micros: u32) -> DateTime<Utc> {
    Utc.timestamp_opt(1_780_000_000 + seconds, micros * 1_000)
        .single()
        .expect("timestamp")
}
