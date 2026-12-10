//! Integration coverage for `SQLite` connection-pool transaction behavior.
//!
//! The test verifies the public connection helper preserves `AsterDrive`'s single-writer `SQLite`
//! semantics: concurrent transactions are serialized by the pool instead of silently opening
//! multiple write-capable `SQLite` connections.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use aster_forge_db::DatabaseConfig;
use aster_forge_db::ExecuteSql as _;
use aster_forge_test::temp::{SqliteTestDatabase, TestTempDir, sqlite_database_url};
use aster_forge_utils::url::CredentialedUrl;
use sea_orm::{Database, TransactionTrait};
use tokio::time::{Duration, timeout};

/// Opens the writer only, as these tests need a bare connection.
async fn connect(
    config: &DatabaseConfig,
) -> Result<sea_orm::DatabaseConnection, aster_forge_db::DbOpenError> {
    config
        .opener()
        .open()
        .await
        .map(|handles| handles.writer().clone())
}

#[tokio::test]
async fn pool_metrics_read_native_snapshot_without_inventing_reader() {
    use aster_forge_db::{DbMetricsRecorder, DbPoolMetric, DbQueryMetric};
    struct PoolSample {
        name: String,
        idle: u32,
        used: u32,
        max: Option<u32>,
    }
    #[derive(Default)]
    struct Capture(std::sync::Mutex<Vec<PoolSample>>);
    impl DbMetricsRecorder for Capture {
        fn enabled(&self) -> bool {
            true
        }
        fn record_db_query(&self, _: &DbQueryMetric) {}
        fn record_db_pool(&self, pool: &DbPoolMetric<'_>) {
            self.0.lock().unwrap().push(PoolSample {
                name: pool.pool.to_owned(),
                idle: pool.idle,
                used: pool.used,
                max: pool.max,
            });
        }
    }
    let recorder = std::sync::Arc::new(Capture::default());
    let handles = (DatabaseConfig {
        url: "sqlite::memory:".into(),
        pool_size: 1,
        retry_count: 0,
    })
    .opener()
    .metrics(recorder.clone())
    .open()
    .await
    .unwrap()
    .attach_reader()
    .await
    .expect("attach the reader");
    handles.record_pool_metrics("main");
    let snapshots = recorder.0.lock().unwrap();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].name, "main.writer");
    assert!(snapshots[0].max.is_some_and(|max| max > 0));
    assert!(snapshots[0].idle + snapshots[0].used <= snapshots[0].max.unwrap());
}

#[expect(
    clippy::disallowed_methods,
    reason = "asserts the raw single-writer pool behavior that Forge transactions rely on"
)]
#[tokio::test]
async fn sqlite_transactions_are_serialized_by_single_connection_pool() {
    let database = SqliteTestDatabase::new("single-connection-pool");
    let cfg = DatabaseConfig {
        url: database.url().into(),
        pool_size: 8,
        retry_count: 0,
    };
    let db = connect(&cfg).await.unwrap();

    let txn = db.begin().await.unwrap();
    let second_begin = timeout(Duration::from_millis(100), db.begin()).await;
    assert!(
        second_begin.is_err(),
        "SQLite should serialize transactions by exposing only one pooled connection"
    );

    txn.commit().await.unwrap();

    let second_txn = timeout(Duration::from_secs(1), db.begin())
        .await
        .expect("second transaction should start after the first commit")
        .unwrap();
    second_txn.commit().await.unwrap();

    db.close().await.unwrap();
}

#[tokio::test]
async fn sqlite_url_preserves_spaces_in_native_temp_paths() {
    let directory = TestTempDir::new("sqlite-url-space");
    let database_path = directory.join("database with space.sqlite3");
    let database_url = sqlite_database_url(&database_path);

    let db = Database::connect(&database_url)
        .await
        .expect("percent-encoded SQLite test URL should connect through SeaORM");
    db.execute_sql("CREATE TABLE path_guard (id INTEGER PRIMARY KEY);")
        .await
        .expect("SQLite test database should use the decoded native path");

    assert!(database_path.is_file());
    db.close().await.expect("SQLite test database should close");
}

/// An unsupported scheme fails validation before any connection, and the error names the scheme
/// but no credential.
#[tokio::test]
async fn unsupported_scheme_never_returns_credentials() {
    for url in [
        CredentialedUrl::from(
            "unsupported://secret-user:secret-password@localhost/database".to_owned(),
        ),
        CredentialedUrl::Credentials {
            base_url: "unsupported://localhost/database".into(),
            username: Some("secret-user".into()),
            password: Some("secret-password".into()),
        },
    ] {
        let config = DatabaseConfig {
            url,
            pool_size: 1,
            retry_count: 0,
        };
        let error = connect(&config).await.unwrap_err();
        assert!(
            matches!(
                &error,
                aster_forge_db::DbOpenError::Config(aster_forge_db::DbConfigProblem::UnsupportedUrlScheme { scheme: Some(scheme) })
                    if scheme == "unsupported"
            ),
            "{error:?}"
        );
        let error = error.to_string();
        assert!(!error.contains("secret-password"), "{error}");
        assert!(!error.contains("secret-user"), "{error}");
    }
}

// Against an unreachable PostgreSQL server.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn retry_diagnostics_redact_separated_credentials() {
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let config = DatabaseConfig {
        // Nothing listens on port 1, so every attempt fails as a retryable connection error.
        url: CredentialedUrl::Credentials {
            base_url: "postgres://127.0.0.1:1/db".into(),
            username: Some("private-user".into()),
            password: Some("private-password#".into()),
        },
        pool_size: 1,
        retry_count: 1,
    };
    let error = logs.capture_future(connect(&config)).await.unwrap_err();
    assert!(
        matches!(&error, aster_forge_db::DbOpenError::Connect(driver)
            if driver.stage() == aster_forge_db::DriverStage::Connect),
        "{error:?}"
    );
    let text = format!("{}\n{error}\n{error:?}", logs.text());
    assert!(text.contains("retrying database operation"), "{text}");
    for secret in ["private-user", "private-password", "private-password%23"] {
        assert!(!text.contains(secret), "{text}");
    }
}
