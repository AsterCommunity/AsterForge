//! Databases for the Forge migration runner tests: one per call, on the shared test containers, dropped by
//! [`TestDatabase::cleanup`]. `SQLite` databases live in a temporary directory.

use aster_forge_db::ExecuteSql as _;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use aster_forge_test::mysql::MysqlTestContainer;
use aster_forge_test::postgres::{PostgresTestContainer, PostgresTestDatabase};
use aster_forge_test::suite::TestContainerSuite;
use aster_forge_test::temp::{TestTempDir, sqlite_database_url};
use sea_orm_migration::sea_orm::{ConnectOptions, Database, DatabaseConnection};

fn suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("aster-forge-runtime-forge-migrations"))
}

fn unique_name(prefix: &str) -> String {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    format!(
        "{prefix}_{}_{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// One database of a test.
pub enum TestDatabase {
    Postgres {
        /// Kept alive while the database is used.
        _container: PostgresTestContainer,
        database: PostgresTestDatabase,
    },
    MySql(MysqlTestContainer, String),
}

impl TestDatabase {
    pub async fn postgres(prefix: &str) -> Self {
        let container = PostgresTestContainer::start(suite()).await;
        let database = container.create_database(&unique_name(prefix)).await;
        Self::Postgres {
            _container: container,
            database,
        }
    }

    pub async fn mysql(prefix: &str) -> Self {
        let container = MysqlTestContainer::start(suite()).await;
        let name = unique_name(prefix);
        container.remember_resource(&name);
        let root = Database::connect(container.root_url())
            .await
            .expect("mysql root");
        root.execute_sql(&format!("CREATE DATABASE `{name}`"))
            .await
            .expect("create database");
        root.close().await.expect("close root");
        Self::MySql(container, name)
    }

    pub fn url(&self) -> String {
        match self {
            Self::Postgres { database, .. } => database.url().to_owned(),
            Self::MySql(container, name) => container.database_url(name),
        }
    }

    pub async fn connect(&self) -> DatabaseConnection {
        Database::connect(self.url()).await.expect("test database")
    }

    pub async fn cleanup(self) {
        match self {
            Self::Postgres { database, .. } => database.cleanup().await,
            Self::MySql(container, name) => {
                let root = Database::connect(container.root_url())
                    .await
                    .expect("mysql root");
                root.execute_sql(&format!("DROP DATABASE IF EXISTS `{name}`"))
                    .await
                    .expect("drop database");
                root.close().await.expect("close root");
                container.forget_resource(&name);
            }
        }
    }
}

/// A file-backed `SQLite` database in `directory` (one connection, so every handle sees it).
pub fn sqlite_options(directory: &TestTempDir, file: &str) -> ConnectOptions {
    let mut options = ConnectOptions::new(sqlite_database_url(directory.join(file)));
    options.max_connections(1);
    options
}
