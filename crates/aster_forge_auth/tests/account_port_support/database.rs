//! Empty databases, one per call: a file-backed `SQLite` database, or one database on the shared
//! `PostgreSQL` and `MySQL` test containers (feature `database-container-tests`).
//! [`TestDatabase::cleanup`] drops it.

use aster_forge_test::temp::{TestTempDir, sqlite_database_url};
use sea_orm::{ConnectOptions, Database, DatabaseConnection};

/// The backends the suite runs on.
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

/// One connection: Forge's `SQLite` writer pool, so every write transaction is serialized.
async fn sqlite(directory: &TestTempDir) -> DatabaseConnection {
    let mut options = ConnectOptions::new(sqlite_database_url(directory.join("accounts.db")));
    options.max_connections(1);
    Database::connect(options).await.expect("sqlite")
}

impl TestDatabase {
    pub async fn new(backend: Backend) -> Self {
        match backend {
            Backend::Sqlite => {
                let directory = TestTempDir::new("auth-account-port");
                let db = sqlite(&directory).await;
                Self {
                    db,
                    owner: Owner::Sqlite(directory),
                }
            }
            #[cfg(feature = "database-container-tests")]
            Backend::Postgres => {
                let container =
                    aster_forge_test::postgres::PostgresTestContainer::start(suite()).await;
                let database = container.create_database(&unique("accounts")).await;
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
                let name = unique("accounts");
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

    /// Another pool on the same database.
    pub async fn connect(&self) -> DatabaseConnection {
        match &self.owner {
            Owner::Sqlite(directory) => sqlite(directory).await,
            #[cfg(feature = "database-container-tests")]
            Owner::Postgres(_, database) => database.connect().await,
            #[cfg(feature = "database-container-tests")]
            Owner::MySql(container, name) => Database::connect(container.database_url(name))
                .await
                .expect("another mysql connection"),
        }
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
