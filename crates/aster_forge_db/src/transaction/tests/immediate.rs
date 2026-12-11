//! `SQLite` write transactions take the writer lock at BEGIN (`BEGIN IMMEDIATE`).
//!
//! Each test opens two writer pools on one WAL file, as two processes (or a product with two
//! pools) would; one pool's single connection would serialize them before BEGIN and prove
//! nothing. A pool with short lock waits (`testing::lock_wait::short_lock_waits`, a 50 ms busy
//! timeout) shows where a writer contends: it fails soon instead of waiting on, so no test sleeps
//! or races.

use super::super::snapshot::begin_read_snapshot;
use super::super::{begin_write, commit, rollback, with_read_snapshot};
use super::super::{with_transaction, with_transaction_effects};
use crate::ExecuteSql as _;
use crate::connection::DatabaseConfig;
use crate::{DatabaseErrorKind, DbError};
use aster_forge_test::temp::SqliteTestDatabase;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

async fn writer_pool(database: &SqliteTestDatabase) -> DatabaseConnection {
    (DatabaseConfig {
        url: database.url().into(),
        pool_size: 1,
        retry_count: 0,
    })
    .opener()
    .open()
    .await
    .expect("sqlite writer should connect")
    .attach_reader()
    .await
    .expect("attach the reader")
    .writer()
    .clone()
}

/// Two writer pools on one file; the second soon fails on a held writer lock.
async fn two_writers(scope: &str) -> (SqliteTestDatabase, DatabaseConnection, DatabaseConnection) {
    let database = SqliteTestDatabase::new(scope);
    let holder = writer_pool(&database).await;
    holder
        .execute_sql(
            "CREATE TABLE counters (id INTEGER PRIMARY KEY, value INTEGER NOT NULL); \
             INSERT INTO counters (id, value) VALUES (1, 0);",
        )
        .await
        .expect("fixture should be created");
    let impatient = writer_pool(&database).await;
    crate::testing::lock_wait::short_lock_waits(&impatient)
        .await
        .expect("short lock waits");
    (database, holder, impatient)
}

async fn value<C: ConnectionTrait>(db: &C) -> Result<i64, DbError> {
    let row = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT value FROM counters WHERE id = 1",
        ))
        .await
        .map_err(DbError::from)?
        .ok_or_else(|| {
            DbError::from(sea_orm::DbErr::Custom(
                "the counter row is missing".to_owned(),
            ))
        })?;
    row.try_get_by_index(0).map_err(DbError::from)
}

async fn set_value<C: ConnectionTrait>(db: &C, value: i64) -> Result<(), DbError> {
    db.execute_sql(&format!("UPDATE counters SET value = {value} WHERE id = 1"))
        .await
        .map(|_| ())
        .map_err(DbError::from)
}

/// A transaction that has run no statement already holds the writer lock: a second
/// `with_transaction` contends at its BEGIN, and its callback never runs. A deferred BEGIN would
/// take no lock, so the callback would run.
#[tokio::test]
async fn a_second_writer_contends_at_begin_before_its_callback_runs() {
    let (_database, holder, impatient) = two_writers("immediate-begin").await;
    let held = begin_write(&holder).await.expect("the holder begins");

    let callbacks = AtomicUsize::new(0);
    let error = with_transaction(&impatient, async |txn| {
        callbacks.fetch_add(1, Ordering::SeqCst);
        value(txn).await
    })
    .await
    .expect_err("the writer lock is held");
    assert_eq!(
        error.database_error_kind(),
        Some(DatabaseErrorKind::LockTimeout),
        "{error}"
    );
    assert_eq!(error.kind(), crate::DbErrorKind::RolledBack);
    assert_eq!(
        callbacks.load(Ordering::SeqCst),
        0,
        "BEGIN failed, not a statement"
    );

    // `with_transaction_effects` begins the same way.
    let error = with_transaction_effects(&impatient, NoEffects, async |txn, _effects| {
        value(txn).await
    })
    .await
    .expect_err("the writer lock is held");
    assert_eq!(
        error.database_error_kind(),
        Some(DatabaseErrorKind::LockTimeout)
    );

    rollback(held).await.expect("the holder ends");
    let read = with_transaction(&impatient, async |txn| value(txn).await)
        .await
        .expect("the lock is free again");
    assert_eq!(read, 0);
}

struct NoEffects;

impl super::super::TransactionEffects for NoEffects {
    async fn finish(self, _outcome: super::super::TransactionOutcome) {}
}

/// A writer with a busy timeout waits at BEGIN while another transaction holds the lock, then
/// runs on the state the holder committed. Its callback can only start after the holder began
/// to commit.
#[tokio::test]
async fn a_waiting_writer_runs_after_the_holder_commits() {
    let (database, holder, _impatient) = two_writers("immediate-wait").await;
    let patient = writer_pool(&database).await;
    let held = begin_write(&holder).await.expect("the holder begins");
    set_value(&held, 1).await.expect("the holder writes");

    let holder_committing = AtomicBool::new(false);
    let waiting = with_transaction(&patient, async |txn| {
        let started_after_commit = holder_committing.load(Ordering::SeqCst);
        let seen = value(txn).await?;
        set_value(txn, seen + 10).await?;
        Ok::<_, DbError>((started_after_commit, seen))
    });
    let release = async {
        tokio::task::yield_now().await;
        holder_committing.store(true, Ordering::SeqCst);
        commit(held).await.expect("the holder commits");
    };
    let (result, ()) = tokio::join!(waiting, release);

    let (started_after_commit, seen) = result.expect("the waiting writer commits");
    assert!(
        started_after_commit,
        "the callback ran while the lock was held"
    );
    assert_eq!(seen, 1, "the waiting writer read the holder's commit");
    assert_eq!(value(&holder).await.expect("read"), 11, "no lost update");
}

/// Regression: in WAL mode a deferred transaction that read, then wrote after another writer
/// committed in between, failed with `SQLITE_BUSY_SNAPSHOT` (no busy wait) and lost the
/// transaction. Holding the writer lock from BEGIN, the other writer is the one that waits (here,
/// with short lock waits, it soon fails and writes nothing), and the transaction commits the
/// value it computed from its read.
#[tokio::test]
async fn a_write_after_a_read_never_meets_a_newer_snapshot() {
    let (_database, holder, impatient) = two_writers("immediate-busy-snapshot").await;

    let other_writer = with_transaction(&holder, async |txn| {
        let seen = value(txn).await?;
        // Another writer commits between this transaction's read and its write.
        let other = set_value(&impatient, 100).await;
        set_value(txn, seen + 1).await?;
        Ok::<_, DbError>(other)
    })
    .await
    .expect("the read-then-write transaction commits");

    let other_error = other_writer.expect_err("the other writer cannot write meanwhile");
    assert_eq!(
        other_error.database_error_kind(),
        Some(DatabaseErrorKind::LockTimeout)
    );
    assert_eq!(value(&holder).await.expect("read"), 1);
    set_value(&impatient, 100)
        .await
        .expect("the other writer writes once the transaction ended");
    assert_eq!(value(&holder).await.expect("read"), 100);
}

/// The same interleaving with a patient other writer: it waits for the transaction and then
/// applies its own update on top, so neither write is lost.
#[tokio::test]
async fn a_concurrent_autocommit_writer_waits_and_both_updates_land() {
    let (database, holder, _impatient) = two_writers("immediate-autocommit").await;
    let patient = writer_pool(&database).await;

    let seen = with_transaction(&holder, async |txn| {
        let seen = value(txn).await?;
        let other = tokio::spawn({
            let patient = patient.clone();
            async move {
                patient
                    .execute_sql("UPDATE counters SET value = value + 10 WHERE id = 1")
                    .await
                    .map(|_| ())
            }
        });
        set_value(txn, seen + 1).await?;
        Ok::<_, DbError>((seen, other))
    })
    .await
    .expect("the read-then-write transaction commits");

    let (seen, other) = seen;
    other
        .await
        .expect("the other writer task finishes")
        .expect("the other writer waited and wrote");
    assert_eq!(seen, 0);
    assert_eq!(value(&holder).await.expect("read"), 11);
}

/// Read snapshots stay deferred and read-only: they take no writer lock, so they run while a
/// write transaction holds it, and see only committed state.
#[tokio::test]
async fn read_snapshots_take_no_writer_lock() {
    let (_database, holder, impatient) = two_writers("immediate-snapshot").await;
    let held = begin_write(&holder).await.expect("the holder begins");
    set_value(&held, 5).await.expect("uncommitted write");

    let seen = with_read_snapshot(&impatient, async |txn| value(txn).await)
        .await
        .expect("a snapshot does not contend for the writer lock");
    assert_eq!(seen, 0, "the holder's write is not committed");

    let snapshot = begin_read_snapshot(&impatient)
        .await
        .expect("begin read snapshot");
    assert_eq!(value(&snapshot).await.expect("read"), 0);
    rollback(snapshot).await.expect("release");

    commit(held).await.expect("the holder commits");
    assert_eq!(value(&impatient).await.expect("read"), 5);
}

/// A nested `with_transaction` is a savepoint: the mode applies only to the top-level BEGIN
/// (`SQLite` refuses a second BEGIN inside a transaction), and the savepoint persists only with
/// the outer transaction.
#[tokio::test]
async fn nested_transactions_stay_savepoints() {
    let (_database, holder, _impatient) = two_writers("immediate-nested").await;

    let error = with_transaction(&holder, async |outer| {
        with_transaction(outer, async |inner| set_value(inner, 7).await).await?;
        assert_eq!(
            value(outer).await?,
            7,
            "the savepoint released into the outer"
        );
        Err::<(), _>(DbError::from(sea_orm::DbErr::Custom(
            "outer rolls back".to_owned(),
        )))
    })
    .await
    .expect_err("the outer transaction fails");
    assert!(matches!(error, DbError::Driver(_)), "{error:?}");
    assert_eq!(value(&holder).await.expect("read"), 0);

    with_transaction(&holder, async |outer| {
        with_transaction(outer, async |inner| set_value(inner, 8).await).await
    })
    .await
    .expect("both commit");
    assert_eq!(value(&holder).await.expect("read"), 8);
}

/// A write transaction on the read-only reader pool fails at BEGIN, before its callback runs;
/// reads there go through a read snapshot.
#[tokio::test]
async fn a_write_transaction_on_the_reader_fails_at_begin() {
    let database = SqliteTestDatabase::new("immediate-reader");
    let handles = (DatabaseConfig {
        url: database.url().into(),
        pool_size: 2,
        retry_count: 0,
    })
    .opener()
    .open()
    .await
    .expect("sqlite writer should connect");
    handles
        .writer()
        .execute_sql(
            "CREATE TABLE counters (id INTEGER PRIMARY KEY, value INTEGER NOT NULL); \
             INSERT INTO counters (id, value) VALUES (1, 3);",
        )
        .await
        .expect("fixture should be created");
    let handles = handles.attach_reader().await.expect("reader attaches");
    assert!(handles.is_sqlite_read_write_split());

    let callbacks = AtomicUsize::new(0);
    let error = with_transaction(handles.reader(), async |txn| {
        callbacks.fetch_add(1, Ordering::SeqCst);
        value(txn).await
    })
    .await
    .expect_err("the reader is read-only");
    assert_eq!(error.kind(), crate::DbErrorKind::RolledBack);
    assert_eq!(callbacks.load(Ordering::SeqCst), 0);
    assert_eq!(
        with_read_snapshot(handles.reader(), async |txn| value(txn).await)
            .await
            .expect("snapshot read"),
        3
    );
}
