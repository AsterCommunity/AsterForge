//! Databases for the migration tests: one per call, from the shared test services, dropped by
//! [`TestDatabase::cleanup`] (or by its guard). `SQLite` databases live in a temporary directory.

use aster_forge_test::mysql::MysqlDatabase;
use aster_forge_test::postgres::PostgresDatabase;
use aster_forge_test::temp::{TestTempDir, sqlite_database_url};
use sea_orm_migration::sea_orm::{ConnectOptions, Database, DatabaseConnection};

/// One database of a test.
pub enum TestDatabase {
    Postgres(PostgresDatabase),
    MySql(MysqlDatabase),
}

impl TestDatabase {
    pub async fn postgres(_prefix: &str) -> Self {
        Self::Postgres(aster_forge_test::postgres().await.database().await)
    }

    pub async fn mysql(_prefix: &str) -> Self {
        Self::MySql(aster_forge_test::mysql().await.database().await)
    }

    pub fn url(&self) -> String {
        match self {
            Self::Postgres(database) => database.url().to_owned(),
            Self::MySql(database) => database.url().to_owned(),
        }
    }

    pub async fn connect(&self) -> DatabaseConnection {
        Database::connect(self.url()).await.expect("test database")
    }

    pub async fn cleanup(self) {
        match self {
            Self::Postgres(database) => database.cleanup().await,
            Self::MySql(database) => database.cleanup().await,
        }
    }
}

/// A file-backed `SQLite` database in `directory` (one connection, so every handle sees it).
pub fn sqlite_options(directory: &TestTempDir, file: &str) -> ConnectOptions {
    let mut options = ConnectOptions::new(sqlite_database_url(directory.join(file)));
    options.max_connections(1);
    options
}
