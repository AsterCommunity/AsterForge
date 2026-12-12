//! One empty database per test on any backend: [`TestDatabase`] over a file-backed `SQLite`
//! fixture ([`crate::temp::SqliteTestDatabase`]) or an isolated database on the suite's shared
//! `PostgreSQL` or `MySQL` container (`PostgresTestContainer::create_database`,
//! `MysqlTestContainer::create_database`; each backend needs its feature). Tests that need one
//! backend's own controls (templates, shared fixtures, grants) use those containers directly.

#![expect(
    clippy::panic,
    reason = "test support: a broken test environment panics with a message (crate docs)"
)]

#[cfg(feature = "mysql")]
use crate::mysql::{MysqlTestContainer, MysqlTestDatabase};
#[cfg(feature = "postgres")]
use crate::postgres::{PostgresTestContainer, PostgresTestDatabase};
#[cfg(any(feature = "mysql", feature = "postgres"))]
use crate::suite::TestContainerSuite;
use crate::temp::SqliteTestDatabase;
use sea_orm::ConnectOptions;
use sea_orm::{Database, DatabaseConnection, Statement};
use std::time::Duration;

/// An empty database for one test, dropped by [`TestDatabase::cleanup`].
///
/// A container database keeps its container handle alive while the test uses it, and has a
/// unique name built from the caller's prefix, so concurrent tests and processes never share one.
#[must_use = "drop the database with `cleanup` when the test is done"]
// With one container backend compiled, `Sqlite` is the only smaller variant; with both, the two
// container variants are the largest pair and the lint does not fire.
#[cfg_attr(
    not(all(feature = "postgres", feature = "mysql")),
    expect(
        clippy::large_enum_variant,
        reason = "one fixture per test, moved a few times: boxing the container saves nothing"
    )
)]
pub enum TestDatabase {
    /// A file-backed `SQLite` database in its own temporary directory.
    Sqlite(SqliteTestDatabase),
    /// An isolated database on the suite's shared `PostgreSQL` container.
    #[cfg(feature = "postgres")]
    Postgres {
        /// Kept alive while the database is used.
        container: PostgresTestContainer,
        /// The database.
        database: PostgresTestDatabase,
    },
    /// An isolated database on the suite's shared `MySQL` container.
    #[cfg(feature = "mysql")]
    MySql {
        /// Kept alive while the database is used.
        container: MysqlTestContainer,
        /// The database.
        database: MysqlTestDatabase,
    },
}

impl TestDatabase {
    /// A file-backed `SQLite` database; `scope` names its temporary directory.
    ///
    /// # Panics
    ///
    /// Panics when the scope is invalid or the directory cannot be created.
    pub fn sqlite(scope: &str) -> Self {
        Self::Sqlite(SqliteTestDatabase::new(scope))
    }

    /// An isolated database named `<prefix>_<random>` on `suite`'s `PostgreSQL` container.
    ///
    /// # Panics
    ///
    /// Panics when the name is not a valid `PostgreSQL` test database name (1-63 ASCII
    /// alphanumeric or `_` characters: keep `prefix` within 46) or the container or database
    /// cannot be created.
    #[cfg(feature = "postgres")]
    pub async fn postgres(suite: &TestContainerSuite, prefix: &str) -> Self {
        let container = PostgresTestContainer::start(suite).await;
        let database = container.create_database(&unique_name(prefix)).await;
        Self::Postgres {
            container,
            database,
        }
    }

    /// An isolated database named `<prefix>_<random>` on `suite`'s `MySQL` container.
    ///
    /// # Panics
    ///
    /// Panics when the name is not a valid `MySQL` test database name (1-64 ASCII alphanumeric
    /// or `_` characters: keep `prefix` within 47) or the container or database cannot be
    /// created.
    #[cfg(feature = "mysql")]
    pub async fn mysql(suite: &TestContainerSuite, prefix: &str) -> Self {
        let container = MysqlTestContainer::start(suite).await;
        let database = container.create_database(&unique_name(prefix)).await;
        Self::MySql {
            container,
            database,
        }
    }

    /// The connection URL, for a test that opens a pool with its own settings.
    #[must_use]
    pub fn url(&self) -> &str {
        match self {
            Self::Sqlite(database) => database.url(),
            #[cfg(feature = "postgres")]
            Self::Postgres { database, .. } => database.url(),
            #[cfg(feature = "mysql")]
            Self::MySql { database, .. } => database.url(),
        }
    }

    /// Opens a new pool on the database. A `SQLite` pool has exactly one connection, so a
    /// session setting or an open transaction applies to every later statement on it, and two
    /// pools contend for the file as two processes would; a container database is retried
    /// while the service becomes ready.
    ///
    /// # Panics
    ///
    /// Panics when the database does not accept a connection.
    pub async fn connect(&self) -> DatabaseConnection {
        match self {
            Self::Sqlite(database) => {
                let mut options = ConnectOptions::new(database.url());
                options.max_connections(1);
                Database::connect(options)
                    .await
                    .unwrap_or_else(|error| panic!("SQLite test database: {error}"))
            }
            #[cfg(feature = "postgres")]
            Self::Postgres { database, .. } => database.connect().await,
            #[cfg(feature = "mysql")]
            Self::MySql { database, .. } => database.connect().await,
        }
    }

    /// Drops the database: a container database is dropped and unregistered, a `SQLite`
    /// directory removed. Close the test's pools first.
    ///
    /// # Panics
    ///
    /// Panics when a container database cannot be dropped.
    pub async fn cleanup(self) {
        match self {
            Self::Sqlite(database) => drop(database),
            #[cfg(feature = "postgres")]
            Self::Postgres { database, .. } => database.cleanup().await,
            #[cfg(feature = "mysql")]
            Self::MySql { database, .. } => database.cleanup().await,
        }
    }
}

/// `<prefix>_` and 16 random hex digits: unique across tests, processes and runs.
#[cfg(any(feature = "mysql", feature = "postgres"))]
fn unique_name(prefix: &str) -> String {
    let nonce: String = aster_forge_utils::id::new_uuid()
        .chars()
        .filter(|digit| *digit != '-')
        .take(16)
        .collect();
    format!("{prefix}_{nonce}")
}

pub(crate) async fn connect_with_retry(database_url: &str, service: &str) -> DatabaseConnection {
    const READY_BUDGET: Duration = Duration::from_mins(1);
    let started = tokio::time::Instant::now();
    loop {
        match Database::connect(database_url).await {
            Ok(database) => return database,
            Err(error) if started.elapsed() >= READY_BUDGET => {
                panic!("{service} test database did not become ready: {error}")
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
}

/// Probe once under a total budget, including connection, query and pool shutdown.
/// Dropping a timed-out probe also drops its owned connection/pool; no cleanup await can hold
/// the fixture lock beyond that same deadline.
pub(crate) async fn fixture_is_usable(url: &str) -> bool {
    use sea_orm::ConnectionTrait;
    let budget = Duration::from_secs(5);
    let mut options = sea_orm::ConnectOptions::new(url);
    options
        .max_connections(1)
        .connect_timeout(budget)
        .sqlx_logging(false);
    bounded_probe(
        budget,
        Box::pin(async move {
            match Database::connect(options).await {
                Ok(connection) => {
                    let usable = connection
                        .execute_raw(Statement::from_string(
                            connection.get_database_backend(),
                            "SELECT 1",
                        ))
                        .await
                        .is_ok();
                    connection.close().await.is_ok() && usable
                }
                Err(_) => false,
            }
        }),
    )
    .await
}

async fn bounded_probe(budget: Duration, probe: impl std::future::Future<Output = bool>) -> bool {
    tokio::time::timeout(budget, probe).await.unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct ConnectionGuard<'a>(&'a AtomicBool);
    impl Drop for ConnectionGuard<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn probe_timeout_cancels_connect_query_and_close_without_retaining_resources() {
        for stalled_stage in 0..3 {
            let released = AtomicBool::new(false);
            let probe = async {
                let _connection = ConnectionGuard(&released);
                for stage in 0..3 {
                    if stage == stalled_stage {
                        std::future::pending::<()>().await;
                    }
                }
                true
            };
            assert!(!bounded_probe(Duration::from_millis(10), probe).await);
            assert!(released.load(Ordering::SeqCst));
        }
        assert!(bounded_probe(Duration::from_secs(1), async { true }).await);
        assert!(!bounded_probe(Duration::from_secs(1), async { false }).await);
    }
}
