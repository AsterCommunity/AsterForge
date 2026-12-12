//! `with_read_snapshot` on the production `SQLite` reader/writer handles.
//!
//! `PostgreSQL` and `MySQL` coverage lives in `tests/transaction_backends.rs`.

use super::super::snapshot::begin_read_snapshot;
use super::super::{rollback, with_read_snapshot};
use super::ProductError;
use crate::DbError;
use crate::ExecuteSql as _;
use crate::connection::{DatabaseConfig, DbHandles};
use aster_forge_test::temp::SqliteTestDatabase;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};

/// File-backed `SQLite` with the same reader/writer split products run.
async fn split_handles(scope: &str) -> (SqliteTestDatabase, DbHandles) {
    let database = SqliteTestDatabase::new(scope);
    let cfg = DatabaseConfig {
        url: database.url().into(),
        pool_size: 4,
        retry_count: 0,
    };
    let handles = cfg
        .opener()
        .open()
        .await
        .expect("sqlite writer should connect");
    handles
        .writer()
        .execute_sql(
            "CREATE TABLE snapshot_items (id INTEGER PRIMARY KEY); \
             INSERT INTO snapshot_items (id) VALUES (1);",
        )
        .await
        .expect("fixture should be created");
    let handles = handles
        .attach_reader()
        .await
        .expect("sqlite reader pool should connect");
    assert!(handles.is_sqlite_read_write_split());
    (database, handles)
}

async fn count<C: ConnectionTrait>(db: &C) -> Result<i64, DbError> {
    let row = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT COUNT(*) FROM snapshot_items",
        ))
        .await
        .map_err(DbError::from)?
        .ok_or_else(|| DbError::from(sea_orm::DbErr::Custom("count returned no row".to_owned())))?;
    row.try_get_by_index(0).map_err(DbError::from)
}

async fn insert(writer: &DatabaseConnection, id: i64) {
    writer
        .execute_sql(&format!("INSERT INTO snapshot_items (id) VALUES ({id});"))
        .await
        .expect("writer insert should commit");
}

#[tokio::test]
async fn reads_inside_the_snapshot_ignore_commits_made_after_the_first_read() {
    let (_database, handles) = split_handles("read-snapshot-isolation").await;
    let writer = handles.writer().clone();

    let (before, after) = with_read_snapshot(handles.reader(), async |txn| {
        let before = count(txn).await?;
        insert(&writer, 2).await;
        let after = count(txn).await?;
        Ok::<_, DbError>((before, after))
    })
    .await
    .expect("snapshot reads should succeed");

    assert_eq!((before, after), (1, 1), "the snapshot must not move");
    assert_eq!(
        count(handles.reader()).await.expect("count"),
        2,
        "a new read sees the commit"
    );
}

#[tokio::test]
async fn the_snapshot_starts_at_the_first_read_not_at_begin() {
    let (_database, handles) = split_handles("read-snapshot-start").await;
    let writer = handles.writer().clone();

    let seen = with_read_snapshot(handles.reader(), async |txn| {
        // Committed before any statement ran in the snapshot.
        insert(&writer, 2).await;
        count(txn).await
    })
    .await
    .expect("snapshot read should succeed");

    assert_eq!(seen, 2);
}

#[tokio::test]
async fn nothing_written_inside_a_snapshot_is_persisted() {
    let (_database, handles) = split_handles("read-snapshot-no-writes").await;

    // The writer handle accepts writes, but the snapshot always rolls back.
    let inside = with_read_snapshot(handles.writer(), async |txn| {
        txn.execute_sql("INSERT INTO snapshot_items (id) VALUES (9);")
            .await
            .map_err(DbError::from)?;
        count(txn).await
    })
    .await
    .expect("the callback itself succeeds");

    assert_eq!(inside, 2, "the write is visible inside the snapshot");
    assert_eq!(count(handles.writer()).await.expect("count"), 1);
}

#[tokio::test]
async fn the_reader_pool_rejects_writes_inside_a_snapshot() {
    let (_database, handles) = split_handles("read-snapshot-query-only").await;

    let error = with_read_snapshot(handles.reader(), async |txn| {
        txn.execute_sql("INSERT INTO snapshot_items (id) VALUES (9);")
            .await
            .map_err(DbError::from)
    })
    .await
    .expect_err("query_only reader must reject writes");

    assert_eq!(error.kind(), crate::DbErrorKind::RolledBack);
    assert_eq!(count(handles.writer()).await.expect("count"), 1);
}

#[tokio::test]
async fn callback_errors_return_unchanged_and_release_the_snapshot() {
    let (_database, handles) = split_handles("read-snapshot-error").await;

    let error = with_read_snapshot(handles.reader(), async |txn| {
        count(txn).await.map_err(ProductError::from)?;
        Err::<(), _>(ProductError::Validation("projection rejected"))
    })
    .await
    .expect_err("callback error should propagate");
    assert_eq!(error, ProductError::Validation("projection rejected"));

    // A held snapshot would pin the WAL; a fresh one must see later commits.
    insert(handles.writer(), 2).await;
    let seen = with_read_snapshot(handles.reader(), async |txn| count(txn).await)
        .await
        .expect("a later snapshot should start");
    assert_eq!(seen, 2);
}

#[tokio::test]
async fn begin_failure_does_not_run_the_callback() {
    let (_database, handles) = split_handles("read-snapshot-begin").await;
    handles
        .reader()
        .close_by_ref()
        .await
        .expect("reader pool should close");
    let mut ran = false;

    let error = with_read_snapshot(handles.reader(), async |_txn| {
        ran = true;
        Ok::<_, DbError>(())
    })
    .await
    .expect_err("begin on a closed pool should fail");

    assert!(!ran);
    // A closed pool hands out no connection: the connect stage, whatever began.
    assert!(
        matches!(&error, DbError::Driver(driver) if driver.stage() == crate::DriverStage::Connect),
        "{error:?}"
    );
}

#[tokio::test]
async fn sqlite_snapshots_pass_no_unsupported_transaction_options() {
    let (_database, handles) = split_handles("read-snapshot-options").await;
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    logs.capture_future(async {
        let txn = begin_read_snapshot(handles.reader())
            .await
            .expect("snapshot should begin");
        rollback(txn).await.expect("snapshot should release");
    })
    .await;
    let text = logs.text();
    assert!(!text.contains("isn't supported"), "{text}");
}

#[tokio::test]
async fn diagnostics_record_the_caller_and_release() {
    let (_database, handles) = split_handles("read-snapshot-diagnostics").await;
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let mut caller_line = 0;
    logs.capture_future(async {
        caller_line = line!() + 1;
        with_read_snapshot(handles.reader(), async |txn| count(txn).await)
            .await
            .expect("snapshot read should succeed");
    })
    .await;
    let text = logs.text();
    assert!(text.contains("db_read_snapshot"), "{text}");
    assert!(
        text.contains(&format!("caller_line={caller_line}")),
        "{text}"
    );
    assert!(text.contains("outcome=read_snapshot_released"), "{text}");
}
