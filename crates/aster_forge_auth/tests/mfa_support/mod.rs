//! Empty databases for the MFA table tests, one per call: a file-backed `SQLite` database, or
//! one database on the shared `PostgreSQL` and `MySQL` test containers (feature
//! `database-container-tests`). [`TestDatabase::cleanup`] drops it.

use aster_forge_db::schema::ForgeReady;
use aster_forge_db_migration::ForgeMigrationsError;
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use aster_forge_test::temp::{TestTempDir, sqlite_database_url};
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
                let directory = TestTempDir::new("auth-mfa");
                // One connection, so every statement sees one database file.
                let mut options =
                    ConnectOptions::new(sqlite_database_url(directory.join("mfa.db")));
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
                let database = container.create_database(&unique("mfa")).await;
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
                let name = unique("mfa");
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
                        ConnectOptions::new(sqlite_database_url(directory.join("mfa.db")));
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
    MigrationLockOptions::new("aster-forge-auth-mfa-test")
}

/// The product startup with the MFA domain extended.
pub async fn migrate_mfa(db: &DatabaseConnection) -> Result<ForgeReady, ForgeMigrationsError> {
    run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new().extend(aster_forge_auth::mfa::migrations()),
        &lock(),
    )
    .await
}
