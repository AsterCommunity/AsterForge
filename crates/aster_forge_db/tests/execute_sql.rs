//! `ExecuteSql` (#191): SQL text reaches the query metrics on every backend, on a connection and
//! inside a transaction, a failure is recorded as one and returned unchanged, and the unprepared
//! path runs what the prepared-statement protocol refuses. `SQLite` always; `PostgreSQL` and
//! `MySQL` with `database-container-tests`.

// The SQLite cases need `sqlite`, the container cases `database-container-tests` (#293).
#![cfg(any(feature = "sqlite", feature = "database-container-tests"))]
#![cfg_attr(
    feature = "sqlite",
    expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")
)]

use aster_forge_db::transaction::{begin_write, commit};
use aster_forge_db::{
    DatabaseConfig, DatabaseErrorKind, DbMetricBackend, DbMetricsRecorder, DbQueryKind,
    DbQueryMetric, DbQueryOutcome, ExecuteSql, database_error_kind,
};
use sea_orm::{ConnectionTrait, DbErr, RuntimeErr};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Capture {
    disabled: bool,
    queries: Mutex<Vec<DbQueryMetric>>,
}

impl Capture {
    fn take(&self) -> Vec<(DbMetricBackend, DbQueryKind, DbQueryOutcome)> {
        self.queries
            .lock()
            .unwrap()
            .drain(..)
            .map(|metric| (metric.backend, metric.kind, metric.outcome))
            .collect()
    }

    // Only the SQLite cases time a statement.
    #[cfg(feature = "sqlite")]
    fn elapsed(&self) -> Vec<std::time::Duration> {
        self.queries
            .lock()
            .unwrap()
            .iter()
            .map(|metric| metric.elapsed)
            .collect()
    }
}

impl DbMetricsRecorder for Capture {
    fn enabled(&self) -> bool {
        !self.disabled
    }

    fn record_db_query(&self, metric: &DbQueryMetric) {
        self.queries.lock().unwrap().push(*metric);
    }
}

fn config(url: &str) -> DatabaseConfig {
    DatabaseConfig {
        url: url.into(),
        pool_size: 1,
        retry_count: 0,
    }
}

/// The driver error passes through: a duplicate key keeps its structured classification.
fn assert_duplicate_key(error: &DbErr) {
    assert!(
        matches!(error, DbErr::Exec(RuntimeErr::SqlxError(_))),
        "{error:?}"
    );
    assert_eq!(
        database_error_kind(error),
        Some(DatabaseErrorKind::UniqueConstraint),
        "{error:?}"
    );
}

/// Both paths, on the writer and in a transaction, record one metric per call with the backend,
/// the leading keyword's kind and the outcome; failures come back unchanged.
async fn records_every_call(url: &str, backend: DbMetricBackend) {
    let capture = Arc::new(Capture::default());
    let db = config(url)
        .opener()
        .metrics(capture.clone())
        .open()
        .await
        .expect("open");
    let recorder: &dyn DbMetricsRecorder = capture.as_ref();
    let writer = db.writer();
    writer
        .execute_sql("DROP TABLE IF EXISTS sql_items")
        .await
        .expect("drop");
    capture.take();

    writer
        .execute_sql("CREATE TABLE sql_items (id integer primary key)")
        .await
        .expect("create");
    writer
        .execute_sql("INSERT INTO sql_items (id) VALUES (1)")
        .await
        .expect("insert");
    assert_duplicate_key(
        &writer
            .execute_sql("INSERT INTO sql_items (id) VALUES (1)")
            .await
            .expect_err("duplicate"),
    );
    writer
        .execute_unprepared_sql("update sql_items set id = 2", Some(recorder))
        .await
        .expect("update");
    // A script of two statements is one call and one metric, of its first statement's kind.
    writer
        .execute_unprepared_sql(
            "INSERT INTO sql_items (id) VALUES (3); DELETE FROM sql_items WHERE id = 3",
            Some(recorder),
        )
        .await
        .expect("script");
    assert_duplicate_key(
        &writer
            .execute_unprepared_sql("INSERT INTO sql_items (id) VALUES (2)", Some(recorder))
            .await
            .expect_err("duplicate"),
    );
    assert_eq!(
        capture.take(),
        vec![
            (backend, DbQueryKind::Ddl, DbQueryOutcome::Succeeded),
            (backend, DbQueryKind::Insert, DbQueryOutcome::Succeeded),
            (backend, DbQueryKind::Insert, DbQueryOutcome::Failed),
            (backend, DbQueryKind::Update, DbQueryOutcome::Succeeded),
            (backend, DbQueryKind::Insert, DbQueryOutcome::Succeeded),
            (backend, DbQueryKind::Insert, DbQueryOutcome::Failed),
        ]
    );

    let txn = begin_write(writer).await.expect("begin");
    capture.take();
    txn.execute_sql("INSERT INTO sql_items (id) VALUES (4)")
        .await
        .expect("insert in the transaction");
    txn.execute_unprepared_sql(
        "DELETE FROM sql_items WHERE id = 4; INSERT INTO sql_items (id) VALUES (5)",
        Some(recorder),
    )
    .await
    .expect("script in the transaction");
    assert_eq!(
        capture.take(),
        vec![
            (backend, DbQueryKind::Insert, DbQueryOutcome::Succeeded),
            (backend, DbQueryKind::Delete, DbQueryOutcome::Succeeded),
        ]
    );
    commit(txn).await.expect("commit");

    let rows = writer
        .query_all_raw(sea_orm::Statement::from_string(
            writer.get_database_backend(),
            "SELECT id FROM sql_items ORDER BY id",
        ))
        .await
        .expect("rows")
        .iter()
        .map(|row| row.try_get_by_index::<i32>(0).expect("id"))
        .collect::<Vec<_>>();
    assert_eq!(rows, vec![2, 5]);
    writer
        .execute_sql("DROP TABLE sql_items")
        .await
        .expect("drop");
    db.close().await.expect("close");
}

/// What the prepared-statement protocol refuses fails through `execute_sql`, unchanged, and runs
/// through `execute_unprepared_sql`, recorded once. `SQLite` refuses nothing of the kind.
#[cfg(feature = "database-container-tests")]
async fn the_unprepared_path_runs_what_the_prepared_protocol_refuses(
    url: &str,
    backend: DbMetricBackend,
    refused: &str,
    kind: DbQueryKind,
) {
    let capture = Arc::new(Capture::default());
    let db = config(url)
        .opener()
        .metrics(capture.clone())
        .open()
        .await
        .expect("open");
    let writer = db.writer();
    writer
        .execute_sql("CREATE TABLE IF NOT EXISTS sql_refused (id integer primary key)")
        .await
        .expect("create");
    capture.take();

    let error = writer.execute_sql(refused).await.expect_err("refused");
    assert!(
        matches!(error, DbErr::Exec(RuntimeErr::SqlxError(_))),
        "{error:?}"
    );
    writer
        .execute_unprepared_sql(refused, Some(capture.as_ref()))
        .await
        .expect("unprepared");
    assert_eq!(
        capture.take(),
        vec![
            (backend, kind, DbQueryOutcome::Failed),
            (backend, kind, DbQueryOutcome::Succeeded)
        ]
    );
    if backend == DbMetricBackend::MySql {
        writer
            .execute_unprepared_sql("UNLOCK TABLES", None)
            .await
            .expect("unlock");
    }
    writer
        .execute_sql("DROP TABLE sql_refused")
        .await
        .expect("drop");
    db.close().await.expect("close");
}

#[cfg(feature = "sqlite")]
mod sqlite {
    use super::{Capture, config};
    use aster_forge_db::{
        DbMetricBackend, DbMetricsRecorder as _, DbQueryKind, DbQueryOutcome, ExecuteSql as _,
    };
    use std::sync::Arc;

    #[tokio::test]
    async fn records_every_call() {
        super::records_every_call("sqlite::memory:", DbMetricBackend::Sqlite).await;
    }

    /// `SQLite` runs a script through the prepared path too, as one call and one metric.
    #[tokio::test]
    async fn a_script_through_execute_sql_is_one_metric() {
        let capture = Arc::new(Capture::default());
        let db = config("sqlite::memory:")
            .opener()
            .metrics(capture.clone())
            .open()
            .await
            .expect("open");
        capture.take();
        db.writer()
            .execute_sql("CREATE TABLE a (id integer); CREATE TABLE b (id integer)")
            .await
            .expect("script");
        db.writer()
            .execute_sql("SELECT * FROM a; SELECT * FROM b")
            .await
            .expect("both tables exist");
        assert_eq!(
            capture.take(),
            vec![
                (
                    DbMetricBackend::Sqlite,
                    DbQueryKind::Ddl,
                    DbQueryOutcome::Succeeded
                ),
                (
                    DbMetricBackend::Sqlite,
                    DbQueryKind::Select,
                    DbQueryOutcome::Succeeded
                ),
            ]
        );
        db.close().await.expect("close");
    }

    /// With no recorder, or a disabled one, the unprepared path records nothing and still runs.
    #[tokio::test]
    async fn no_recorder_or_a_disabled_one_records_nothing() {
        let disabled = Capture {
            disabled: true,
            ..Capture::default()
        };
        assert!(!disabled.enabled());
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("sqlite");
        db.execute_unprepared_sql("CREATE TABLE a (id integer)", None)
            .await
            .expect("no recorder");
        db.execute_unprepared_sql("INSERT INTO a (id) VALUES (1)", Some(&disabled))
            .await
            .expect("disabled recorder");
        db.execute_unprepared_sql("INSERT INTO missing (id) VALUES (1)", Some(&disabled))
            .await
            .expect_err("missing table");
        assert_eq!(disabled.take(), vec![]);
        db.close().await.expect("close");
    }

    /// The unprepared path times the call (with `Instant`): a statement that does real work
    /// takes longer than nothing.
    #[tokio::test]
    async fn the_unprepared_timing_covers_the_statement() {
        let capture = Capture::default();
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("sqlite");
        db.execute_unprepared_sql(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200000) \
             SELECT count(*) FROM n",
            Some(&capture),
        )
        .await
        .expect("recursive count");
        let elapsed = capture.elapsed();
        assert_eq!(elapsed.len(), 1);
        assert!(elapsed[0] > std::time::Duration::ZERO, "{elapsed:?}");
        db.close().await.expect("close");
    }
}

#[cfg(feature = "database-container-tests")]
mod containers {
    use aster_forge_db::{DbMetricBackend, DbQueryKind};
    use aster_forge_test::mysql::MysqlTestContainer;
    use aster_forge_test::postgres::PostgresTestContainer;
    use aster_forge_test::suite::TestContainerSuite;

    fn suite() -> TestContainerSuite {
        TestContainerSuite::new("asterforge-db-execute-sql")
    }

    #[tokio::test]
    async fn postgres_records_every_call() {
        let container = PostgresTestContainer::start(&suite()).await;
        let database = container.create_database("execute_sql").await;
        super::records_every_call(database.url(), DbMetricBackend::Postgres).await;
        // The extended protocol refuses several statements in one; the simple protocol runs them.
        super::the_unprepared_path_runs_what_the_prepared_protocol_refuses(
            database.url(),
            DbMetricBackend::Postgres,
            "SELECT 1; SELECT 2",
            DbQueryKind::Select,
        )
        .await;
        database.cleanup().await;
    }

    #[tokio::test]
    async fn mysql_records_every_call() {
        let container = MysqlTestContainer::start(&suite()).await;
        let database = container
            .create_database(&format!("execute_sql_{}", uuid::Uuid::new_v4().simple()))
            .await;
        let url = database.url().to_owned();
        super::records_every_call(&url, DbMetricBackend::MySql).await;
        // `LOCK TABLES` is outside the prepared-statement protocol (error 1295).
        super::the_unprepared_path_runs_what_the_prepared_protocol_refuses(
            &url,
            DbMetricBackend::MySql,
            "LOCK TABLES sql_refused WRITE",
            DbQueryKind::Other,
        )
        .await;
        database.cleanup().await;
    }
}
