//! `Database::connect(..).metrics(..).open()` and `DbHandles::attach_reader`: query metrics reach
//! `aster_forge_db`'s own recorder trait, with no metrics backend involved.
use aster_forge_db::{
    Database, DatabaseConfig, DbError, DbHandles, DbMetricBackend, DbMetricsRecorder, DbQueryKind,
    DbQueryMetric, ExecuteSql as _,
};
use aster_forge_test::temp::SqliteTestDatabase;
use aster_forge_utils::url::CredentialedUrl;
use sea_orm::{ConnectionTrait, Statement};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Capture {
    disabled: bool,
    queries: Mutex<Vec<DbQueryMetric>>,
}

impl Capture {
    fn kinds(&self) -> Vec<(DbMetricBackend, DbQueryKind, bool)> {
        self.queries
            .lock()
            .unwrap()
            .iter()
            .map(|metric| (metric.backend, metric.kind, metric.failed))
            .collect()
    }

    fn clear(&self) {
        self.queries.lock().unwrap().clear();
    }
}

// Implements only the required methods: `record_db_pool` keeps its no-op default.
impl DbMetricsRecorder for Capture {
    fn enabled(&self) -> bool {
        !self.disabled
    }

    fn record_db_query(&self, metric: &DbQueryMetric) {
        self.queries.lock().unwrap().push(*metric);
    }
}

fn config(url: &str, pool_size: u32) -> DatabaseConfig {
    DatabaseConfig {
        url: url.into(),
        pool_size,
        retry_count: 0,
    }
}

const SQLITE: DbMetricBackend = DbMetricBackend::Sqlite;

#[tokio::test]
async fn with_metrics_every_query_is_recorded_with_backend_kind_and_outcome() {
    let capture = Arc::new(Capture::default());
    let db = Database::connect(&config("sqlite::memory:", 1))
        .metrics(capture.clone())
        .open()
        .await
        .unwrap();
    capture.clear();

    let writer = db.writer();
    writer
        .execute_sql("CREATE TABLE items (id integer primary key)")
        .await
        .unwrap();
    writer
        .execute_sql("INSERT INTO items (id) VALUES (1)")
        .await
        .unwrap();
    writer.execute_sql("update items set id = 2").await.unwrap();
    writer.execute_sql("SELECT id FROM items").await.unwrap();
    writer.execute_sql("DELETE FROM items").await.unwrap();
    writer
        .execute_sql("SELECT id FROM missing_table")
        .await
        .unwrap_err();

    assert_eq!(
        capture.kinds(),
        vec![
            (SQLITE, DbQueryKind::Ddl, false),
            (SQLITE, DbQueryKind::Insert, false),
            (SQLITE, DbQueryKind::Update, false),
            (SQLITE, DbQueryKind::Select, false),
            (SQLITE, DbQueryKind::Delete, false),
            (SQLITE, DbQueryKind::Select, true),
        ]
    );
    db.close().await.unwrap();
}

#[tokio::test]
async fn without_metrics_the_handles_keep_no_recorder() {
    let db = Database::connect(&config("sqlite::memory:", 1))
        .open()
        .await
        .unwrap();
    db.writer().execute_sql("SELECT 1").await.unwrap();
    assert!(format!("{db:?}").contains("metrics: false"), "{db:?}");
    // Pool sampling without a recorder does nothing (and does not panic).
    db.record_pool_metrics("main");
    db.close().await.unwrap();
}

#[tokio::test]
async fn a_disabled_recorder_gets_no_query_callback() {
    let capture = Arc::new(Capture {
        disabled: true,
        ..Capture::default()
    });
    let db = Database::connect(&config("sqlite::memory:", 1))
        .metrics(capture.clone())
        .open()
        .await
        .unwrap();
    db.writer().execute_sql("SELECT 1").await.unwrap();
    db.writer()
        .execute_sql("SELECT * FROM missing_table")
        .await
        .unwrap_err();
    assert_eq!(capture.kinds(), vec![]);
    db.close().await.unwrap();
}

#[tokio::test]
async fn the_reader_is_the_writer_until_attached_and_then_records_through_the_same_recorder() {
    let database = SqliteTestDatabase::new("query-metrics-attach");
    let capture = Arc::new(Capture::default());
    let mut db = Database::connect(&config(database.url(), 2))
        .metrics(capture.clone())
        .open()
        .await
        .unwrap();
    // Before attaching, reads and writes both go through the single writer connection.
    assert!(!db.sqlite_read_write_split());
    db.reader()
        .execute_sql("CREATE TABLE items (id integer)")
        .await
        .unwrap();
    db.reader()
        .execute_sql("INSERT INTO items (id) VALUES (1)")
        .await
        .unwrap();

    db.attach_reader().await.unwrap();
    assert!(db.sqlite_read_write_split());
    capture.clear();
    db.reader()
        .execute_sql("SELECT id FROM items")
        .await
        .unwrap();
    // The attached reader pool is query_only: a write through it fails and is recorded as failed.
    db.reader()
        .execute_sql("INSERT INTO items (id) VALUES (2)")
        .await
        .unwrap_err();
    db.writer()
        .execute_sql("INSERT INTO items (id) VALUES (3)")
        .await
        .unwrap();

    assert_eq!(
        capture.kinds(),
        vec![
            (SQLITE, DbQueryKind::Select, false),
            (SQLITE, DbQueryKind::Insert, true),
            (SQLITE, DbQueryKind::Insert, false),
        ]
    );
    db.close().await.unwrap();
}

#[tokio::test]
async fn attach_on_a_fresh_sqlite_file_after_the_migration_without_metrics() {
    let database = SqliteTestDatabase::new("query-metrics-fresh");
    assert!(!database.path().exists());
    let mut db = Database::connect(&config(database.url(), 3))
        .open()
        .await
        .unwrap();
    // The product's migration creates the schema on the writer first.
    db.writer()
        .execute_sql("CREATE TABLE settings (key text primary key)")
        .await
        .unwrap();
    db.writer()
        .execute_sql("INSERT INTO settings (key) VALUES ('ready')")
        .await
        .unwrap();

    db.attach_reader().await.unwrap();
    assert!(db.sqlite_read_write_split());
    let row = db
        .reader()
        .query_one_raw(Statement::from_string(
            db.reader().get_database_backend(),
            "SELECT key FROM settings",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.try_get_by_index::<String>(0).unwrap(), "ready");
    db.close().await.unwrap();
}

fn assert_already_attached(error: &DbError) {
    assert!(matches!(error, DbError::ReaderAlreadyAttached), "{error}");
}

#[tokio::test]
async fn attaching_twice_is_an_error_and_leaves_the_handles_usable() {
    let database = SqliteTestDatabase::new("query-metrics-twice");
    let mut db = Database::connect(&config(database.url(), 2))
        .open()
        .await
        .unwrap();
    db.attach_reader().await.unwrap();
    assert_already_attached(&db.attach_reader().await.unwrap_err());
    assert!(db.sqlite_read_write_split());
    db.reader().execute_sql("SELECT 1").await.unwrap();
    db.close().await.unwrap();
}

#[tokio::test]
async fn attach_without_a_separate_reader_keeps_reading_through_the_writer() {
    // In-memory SQLite has no separate reader pool; a wrapped connection has no configuration.
    let opened = Database::connect(&config("sqlite::memory:", 4))
        .open()
        .await
        .unwrap();
    let wrapped = DbHandles::single(opened.writer().clone());
    for mut db in [opened, wrapped] {
        db.attach_reader().await.unwrap();
        assert!(!db.sqlite_read_write_split());
        // Reads and writes still share the writer, so the reader can write.
        db.reader()
            .execute_sql("CREATE TABLE IF NOT EXISTS t (id integer)")
            .await
            .unwrap();
        assert_already_attached(&db.attach_reader().await.unwrap_err());
    }
}

// Against an unreachable PostgreSQL server.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn open_rejects_an_invalid_configuration_before_connecting() {
    // An unreachable server with many retries: only validation can fail this fast and
    // non-retryably.
    let unreachable = "postgres://user@127.0.0.1:1/app";
    for (config, expected) in [
        (
            DatabaseConfig {
                url: unreachable.into(),
                pool_size: 0,
                retry_count: 50,
            },
            "pool_size must be at least 1",
        ),
        (
            DatabaseConfig {
                url: "   ".into(),
                pool_size: 1,
                retry_count: 50,
            },
            "the database URL is empty",
        ),
        (
            DatabaseConfig::new(CredentialedUrl::Credentials {
                base_url: "postgres://existing@127.0.0.1:1/app".into(),
                username: Some("user".into()),
                password: None,
            }),
            "must not include userinfo",
        ),
    ] {
        assert!(config.validate().is_err());
        let started = std::time::Instant::now();
        let error = Database::connect(&config).open().await.unwrap_err();
        assert!(matches!(error, DbError::Config(_)), "{error}");
        assert!(!error.is_retryable());
        let text = std::error::Error::source(&error)
            .map_or_else(|| error.to_string(), ToString::to_string);
        assert!(text.contains(expected), "{text}");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }
    // The boundary: one connection is valid.
    let valid = config("sqlite::memory:", 1);
    valid.validate().unwrap();
    Database::connect(&valid)
        .open()
        .await
        .unwrap()
        .close()
        .await
        .unwrap();
}
