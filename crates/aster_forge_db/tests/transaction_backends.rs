//! Real-driver coverage for read snapshots, row locking, commit outcomes and a
//! scenario task that is not `Send` pausing inside a transaction.
//!
//! `SQLite` semantics are covered by the crate's unit tests; these tests prove
//! the `PostgreSQL`/`MySQL` paths against real servers.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::future_not_send,
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::testing::interleave::Scenario;
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};

use aster_forge_db::lock::{Locked, LockedOne, LockingSelect};
use aster_forge_db::testing::commit_failure::fail_commit;
use aster_forge_db::transaction::{
    TransactionEffects, TransactionOutcome, with_read_snapshot, with_transaction,
    with_transaction_effects,
};
use aster_forge_db::{DatabaseConfig, DatabaseErrorKind, DbError};
use aster_forge_test::{
    mysql::MysqlTestContainer, postgres::PostgresTestContainer, suite::TestContainerSuite,
};
use sea_orm::{ConnectionTrait, DatabaseConnection, EntityTrait, Statement};
use tokio::sync::{Barrier, Notify};
use tokio::task::LocalSet;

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

/// Upper bound for a coordinated two-connection scenario. A branch that fails
/// before signalling would otherwise leave the other one waiting forever.
const COORDINATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Last phase a coordinated scenario reached, reported when it times out.
#[derive(Default)]
struct Phase(Mutex<&'static str>);

impl Phase {
    fn enter(&self, phase: &'static str) {
        *self.0.lock().expect("phase lock") = phase;
    }

    fn current(&self) -> &'static str {
        *self.0.lock().expect("phase lock")
    }
}

mod lock_row {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "lock_rows")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: i64,
        pub value: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

fn test_suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("asterforge-db-transactions"))
}

async fn pool(url: &str) -> DatabaseConnection {
    connect(&DatabaseConfig {
        url: url.into(),
        pool_size: 4,
        retry_count: 0,
    })
    .await
    .expect("test database should connect")
}

async fn seed(db: &DatabaseConnection) {
    db.execute_sql("CREATE TABLE lock_rows (id BIGINT PRIMARY KEY, value BIGINT NOT NULL)")
        .await
        .expect("table should be created");
    db.execute_sql("INSERT INTO lock_rows (id, value) VALUES (1, 0), (2, 0)")
        .await
        .expect("rows should be seeded");
}

async fn count<C: ConnectionTrait>(db: &C) -> Result<i64, DbError> {
    let row = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            "SELECT COUNT(*) AS n FROM lock_rows",
        ))
        .await
        .map_err(DbError::from)?
        .ok_or_else(|| DbError::from(sea_orm::DbErr::Custom("count returned no row".to_owned())))?;
    row.try_get_by_index(0).map_err(DbError::from)
}

/// Selection and projection agree although another connection commits in between.
async fn assert_snapshot_isolation(db: &DatabaseConnection) {
    let (before, after) = with_read_snapshot(db, async |txn| {
        let before = count(txn).await?;
        db.execute_sql("INSERT INTO lock_rows (id, value) VALUES (3, 0)")
            .await
            .map_err(DbError::from)?;
        let after = count(txn).await?;
        Ok::<_, DbError>((before, after))
    })
    .await
    .expect("snapshot reads should succeed");
    assert_eq!((before, after), (2, 2), "the snapshot must not move");
    assert_eq!(count(db).await.expect("count"), 3);
}

/// The snapshot is `READ ONLY`: a write fails and nothing is persisted.
async fn assert_snapshot_rejects_writes(db: &DatabaseConnection) {
    let error = with_read_snapshot(db, async |txn| {
        txn.execute_sql("INSERT INTO lock_rows (id, value) VALUES (9, 0)")
            .await
            .map_err(DbError::from)
    })
    .await
    .expect_err("a read-only snapshot must reject writes");
    assert_eq!(
        error.kind(),
        aster_forge_db::DbErrorKind::RolledBack,
        "{error:?}"
    );
    assert_eq!(count(db).await.expect("count"), 3);
}

/// A second locker waits for the first; with a short lock timeout it fails
/// with a classified lock timeout, and after the first commits it reads the
/// committed value. The contender's wait is short: `set_local` sets it in its
/// transaction (`PostgreSQL`'s `SET LOCAL`), or `contender` is a one-connection
/// pool with `short_lock_waits`.
async fn assert_locked_reads_serialize(
    db: &DatabaseConnection,
    contender: &DatabaseConnection,
    set_local: Option<&str>,
) {
    let locked = Notify::new();
    let contender_done = Notify::new();
    let phase = Phase::default();

    let holder = with_transaction(db, async |txn| {
        phase.enter("holder locking row 1");
        let LockedOne::Found(row) = lock_row::Entity::find_by_id(1)
            .one_for_update(txn)
            .await
            .map_err(DbError::from)?
        else {
            return Err(DbError::from(sea_orm::DbErr::Custom(
                "row 1 missing".to_owned(),
            )));
        };
        let row = row.into_row();
        locked.notify_one();
        phase.enter("holder waiting for the contender");
        contender_done.notified().await;
        phase.enter("holder writing");
        txn.execute_sql(&format!(
            "UPDATE lock_rows SET value = {} WHERE id = 1",
            row.value + 1
        ))
        .await
        .map_err(DbError::from)?;
        Ok::<_, DbError>(())
    });
    let contender = async {
        locked.notified().await;
        phase.enter("contender waiting for the lock");
        let result = with_transaction(contender, async |txn| {
            if let Some(set_local) = set_local {
                txn.execute_sql(set_local).await.map_err(DbError::from)?;
            }
            lock_row::Entity::find_by_id(1)
                .one_for_update(txn)
                .await
                .map(|row| matches!(row, LockedOne::Found(_)))
                .map_err(DbError::from)
        })
        .await;
        contender_done.notify_one();
        result
    };
    let Ok((holder, contender)) = tokio::time::timeout(COORDINATION_TIMEOUT, async {
        tokio::join!(holder, contender)
    })
    .await
    else {
        panic!(
            "locked read scenario timed out in phase: {}",
            phase.current()
        );
    };

    holder.expect("the lock holder should commit");
    let error = contender.expect_err("the contender must not read through the lock");
    assert_eq!(
        error.database_error_kind(),
        Some(DatabaseErrorKind::LockTimeout),
        "{error:?}"
    );

    let after = with_transaction(db, async |txn| {
        Ok::<_, DbError>(
            lock_row::Entity::find_by_id(1)
                .one_for_update(txn)
                .await
                .map_err(DbError::from)?
                .into_option()
                .map(Locked::into_row),
        )
    })
    .await
    .expect("locked read should succeed once the holder committed")
    .expect("row 1 exists");
    assert_eq!(after.value, 1);
}

#[tokio::test]
async fn postgres_read_snapshot_and_row_locks() {
    let container = PostgresTestContainer::start(test_suite()).await;
    let database = container.create_database("forge_transactions").await;
    let db = pool(database.url()).await;
    seed(&db).await;

    assert_snapshot_isolation(&db).await;
    assert_snapshot_rejects_writes(&db).await;
    assert_locked_reads_serialize(&db, &db, Some("SET LOCAL lock_timeout = '200ms'")).await;
    assert_injected_commit_failure_is_unknown(&db).await;
    assert_aborted_transaction_is_not_reported_committed(&db).await;
    assert_local_task_pauses_inside_a_transaction(&db).await;

    db.close().await.expect("pool should close");
    database.cleanup().await;
}

#[tokio::test]
async fn mysql_read_snapshot_and_row_locks() {
    let container = MysqlTestContainer::start(test_suite()).await;
    let name = format!("forge_transactions_{}", std::process::id());
    container.create_shared_database(&name).await;
    let db = pool(&container.database_url(&name)).await;
    seed(&db).await;

    assert_snapshot_isolation(&db).await;
    assert_snapshot_rejects_writes(&db).await;
    let contender = connect(&DatabaseConfig {
        url: container.database_url(&name).into(),
        pool_size: 1,
        retry_count: 0,
    })
    .await
    .expect("contender");
    aster_forge_db::testing::lock_wait::short_lock_waits(&contender)
        .await
        .expect("short lock waits");
    assert_locked_reads_serialize(&db, &contender, None).await;
    contender.close().await.expect("contender should close");
    assert_commit_failure_injection_is_unsupported(&db).await;
    assert_local_task_pauses_inside_a_transaction(&db).await;

    db.close().await.expect("pool should close");
    container.drop_shared_database(&name).await;
}

/// One `SHOW` setting on `PostgreSQL` as text (`statement_timeout`, `lock_timeout`).
async fn show_setting(db: &DatabaseConnection, name: &str) -> String {
    let row = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            format!("SHOW {name}"),
        ))
        .await
        .expect("setting query")
        .expect("setting row");
    row.try_get_by_index(0).expect("setting value")
}

/// One integer expression on `MySQL`.
async fn number(db: &DatabaseConnection, sql: &str) -> i64 {
    let row = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            sql.to_owned(),
        ))
        .await
        .expect("number query")
        .expect("number row");
    row.try_get_by_index(0).expect("number value")
}

/// Forge sets no statement or lock timeout on a `PostgreSQL` connection (#91): the server
/// defaults stay in effect, and a product bounds its own pool with the URL `options` parameter.
#[tokio::test]
async fn postgres_forge_pool_leaves_statement_and_lock_timeouts_to_the_server() {
    let container = PostgresTestContainer::start(test_suite()).await;
    let database = container.create_database("forge_timeouts").await;
    let db = pool(database.url()).await;
    assert_eq!(show_setting(&db, "statement_timeout").await, "0");
    assert_eq!(show_setting(&db, "lock_timeout").await, "0");

    let bounded_url = format!(
        "{}?options=-c%20statement_timeout%3D5s%20-c%20lock_timeout%3D5s",
        database.url()
    );
    let bounded = pool(&bounded_url).await;
    assert_eq!(show_setting(&bounded, "statement_timeout").await, "5s");
    assert_eq!(show_setting(&bounded, "lock_timeout").await, "5s");
    bounded.close().await.expect("close bounded pool");
    db.close().await.expect("close pool");
    database.cleanup().await;
}

/// Forge sets no session statement or lock timeout on a `MySQL` connection (#91): every value
/// stays at the server's global default.
#[tokio::test]
async fn mysql_forge_pool_leaves_statement_and_lock_timeouts_to_the_server() {
    let container = MysqlTestContainer::start(test_suite()).await;
    let name = format!("forge_timeouts_{}", uuid::Uuid::new_v4().simple());
    container.create_shared_database(&name).await;
    let db = pool(&container.database_url(&name)).await;
    for (session, global) in [
        (
            "SELECT CAST(@@session.innodb_lock_wait_timeout AS SIGNED)",
            "SELECT CAST(@@global.innodb_lock_wait_timeout AS SIGNED)",
        ),
        (
            "SELECT CAST(@@session.lock_wait_timeout AS SIGNED)",
            "SELECT CAST(@@global.lock_wait_timeout AS SIGNED)",
        ),
    ] {
        assert_eq!(
            number(&db, session).await,
            number(&db, global).await,
            "{session}"
        );
    }
    assert_eq!(
        number(&db, "SELECT CAST(@@session.max_execution_time AS SIGNED)").await,
        0
    );
    db.close().await.expect("close pool");
    container.drop_shared_database(&name).await;
}

async fn value_of<C: ConnectionTrait>(db: &C, id: i64) -> Result<i64, DbError> {
    lock_row::Entity::find_by_id(id)
        .one(db)
        .await
        .map_err(DbError::from)?
        .map(|row| row.value)
        .ok_or_else(|| DbError::from(sea_orm::DbErr::Custom(format!("row {id} missing"))))
}

/// A scenario task whose future is not `Send` (it holds an `Rc` across its
/// pause point, as an actix-web handler holds its `HttpRequest`) stops between
/// a read and the write that depends on it, inside a real transaction, while
/// another connection commits a write to the same row. Released, it writes its
/// older read over that write: the lost update the interleaving forces.
async fn assert_local_task_pauses_inside_a_transaction(db: &DatabaseConnection) {
    db.execute_sql("INSERT INTO lock_rows (id, value) VALUES (300, 0)")
        .await
        .expect("row 300 should be seeded");
    LocalSet::new()
        .run_until(async {
            let scenario = Scenario::new();
            let after_read = scenario.arm("lock_rows.after_read").expect("arm");
            let task_db = db.clone();
            let a = scenario.spawn_local("a", async move {
                let request = Rc::new("request");
                let written = with_transaction(&task_db, async |txn| {
                    let read = value_of(txn, 300).await?;
                    aster_forge_db::pause_point!("lock_rows.after_read");
                    txn.execute_sql(&format!(
                        "UPDATE lock_rows SET value = {} WHERE id = 300",
                        read + 1
                    ))
                    .await
                    .map_err(DbError::from)?;
                    Ok::<_, DbError>(read + 1)
                })
                .await;
                drop(request);
                written
            });

            let paused = after_read.reached().await.expect("a has read row 300");
            assert_eq!(paused.task(), "a");
            db.execute_sql("UPDATE lock_rows SET value = 10 WHERE id = 300")
                .await
                .expect("the concurrent write should commit while a waits");
            assert_eq!(value_of(db, 300).await.expect("value"), 10);
            paused.release();
            assert_eq!(a.join().await.expect("a finishes").expect("a commits"), 1);
        })
        .await;
    assert_eq!(
        value_of(db, 300).await.expect("value"),
        1,
        "a wrote its older read over the concurrent write"
    );
    db.execute_sql("DELETE FROM lock_rows WHERE id = 300")
        .await
        .expect("cleanup");
}

/// `fail_commit` ends the `PostgreSQL` session during COMMIT, also under
/// `SET CONSTRAINTS ALL IMMEDIATE`; the write never commits and the outcome is
/// reported unknown.
async fn assert_injected_commit_failure_is_unknown(db: &DatabaseConnection) {
    let before = count(db).await.expect("count before");
    for _ in 0..2 {
        let outcome = Arc::new(Mutex::new(None));
        let error = with_transaction_effects(
            db,
            Signal {
                outcome: Arc::clone(&outcome),
                finished: Arc::new(Notify::new()),
            },
            async |txn, _effects| {
                // Even with every constraint forced immediate, the injection
                // must fail at COMMIT, not at its own INSERT.
                txn.execute_sql("SET CONSTRAINTS ALL IMMEDIATE")
                    .await
                    .map_err(DbError::from)?;
                txn.execute_sql("INSERT INTO lock_rows (id, value) VALUES (100, 0)")
                    .await
                    .map_err(DbError::from)?;
                fail_commit(txn).await
            },
        )
        .await
        .expect_err("the injected commit failure must surface");
        assert_eq!(
            error.kind(),
            aster_forge_db::DbErrorKind::OutcomeUnknown,
            "{error:?}"
        );
        assert_eq!(
            *outcome.lock().expect("outcome lock"),
            Some(TransactionOutcome::CommitOutcomeUnknown)
        );
    }
    assert_eq!(count(db).await.expect("count after"), before);
}

/// A callback that swallows a failed statement leaves a `PostgreSQL`
/// transaction aborted; its COMMIT then rolls back without an error. That
/// must surface as a known rollback, never as `Committed`, so irreversible
/// effects do not run for writes that were discarded.
async fn assert_aborted_transaction_is_not_reported_committed(db: &DatabaseConnection) {
    let before = count(db).await.expect("count before");
    let outcome = Arc::new(Mutex::new(None));
    let error = with_transaction_effects(
        db,
        Signal {
            outcome: Arc::clone(&outcome),
            finished: Arc::new(Notify::new()),
        },
        async |txn, _effects| {
            txn.execute_sql("INSERT INTO lock_rows (id, value) VALUES (200, 0)")
                .await
                .map_err(DbError::from)?;
            // Duplicate primary key; the product code ignores the failure.
            let _ = txn
                .execute_sql("INSERT INTO lock_rows (id, value) VALUES (1, 0)")
                .await;
            Ok::<_, DbError>(())
        },
    )
    .await
    .expect_err("an aborted transaction did not commit");
    assert_eq!(
        error.kind(),
        aster_forge_db::DbErrorKind::RolledBack,
        "{error:?}"
    );
    assert_eq!(
        *outcome.lock().expect("outcome lock"),
        Some(TransactionOutcome::RolledBack)
    );
    assert_eq!(count(db).await.expect("count after"), before);

    // A healthy transaction still commits exactly once.
    let outcome = Arc::new(Mutex::new(None));
    with_transaction_effects(
        db,
        Signal {
            outcome: Arc::clone(&outcome),
            finished: Arc::new(Notify::new()),
        },
        async |txn, _effects| {
            txn.execute_sql("INSERT INTO lock_rows (id, value) VALUES (201, 0)")
                .await
                .map_err(DbError::from)?;
            Ok::<_, DbError>(())
        },
    )
    .await
    .expect("a healthy transaction commits");
    assert_eq!(
        *outcome.lock().expect("outcome lock"),
        Some(TransactionOutcome::Committed)
    );
    assert_eq!(count(db).await.expect("count after commit"), before + 1);
    db.execute_sql("DELETE FROM lock_rows WHERE id = 201")
        .await
        .expect("cleanup");
}

/// `fail_commit` is `PostgreSQL` only, so on `MySQL` it refuses instead of
/// letting the commit succeed.
async fn assert_commit_failure_injection_is_unsupported(db: &DatabaseConnection) {
    let error = with_transaction(db, async |txn| fail_commit(txn).await)
        .await
        .expect_err("injection must refuse on MySQL");
    assert!(error.to_string().contains("not supported"), "{error}");
    assert_eq!(error.kind(), aster_forge_db::DbErrorKind::RolledBack);
}

/// Effects that record their outcome and signal when they ran.
struct Signal {
    outcome: Arc<Mutex<Option<TransactionOutcome>>>,
    finished: Arc<Notify>,
}

impl TransactionEffects for Signal {
    async fn finish(self, outcome: TransactionOutcome) {
        *self.outcome.lock().expect("outcome lock") = Some(outcome);
        self.finished.notify_one();
    }
}

/// Two SERIALIZABLE transactions in a write-skew cycle: the second committer
/// is cancelled at COMMIT with SQLSTATE 40001, a failure that proves the
/// server rolled back. Its effects must see `RolledBack`, not an unknown
/// outcome.
#[tokio::test]
async fn postgres_serialization_failure_at_commit_is_a_known_rollback() {
    let container = PostgresTestContainer::start(test_suite()).await;
    let database = container.create_database("forge_commit_outcome").await;
    let db = pool(database.url()).await;
    seed(&db).await;

    let read_done = Barrier::new(2);
    let write_done = Barrier::new(2);
    let first_finished = Arc::new(Notify::new());
    let first_outcome = Arc::new(Mutex::new(None));
    let second_outcome = Arc::new(Mutex::new(None));
    let phase = Phase::default();

    let skew = async |txn: &sea_orm::DatabaseTransaction, read_id: i64, write_id: i64| {
        phase.enter("reading under SERIALIZABLE");
        txn.execute_sql("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE")
            .await
            .map_err(DbError::from)?;
        lock_row::Entity::find_by_id(read_id)
            .one(txn)
            .await
            .map_err(DbError::from)?;
        phase.enter("waiting for both reads");
        read_done.wait().await;
        phase.enter("writing");
        txn.execute_sql(&format!(
            "UPDATE lock_rows SET value = 1 WHERE id = {write_id}"
        ))
        .await
        .map_err(DbError::from)?;
        phase.enter("waiting for both writes");
        write_done.wait().await;
        Ok::<_, DbError>(())
    };

    let first = with_transaction_effects(
        &db,
        Signal {
            outcome: Arc::clone(&first_outcome),
            finished: Arc::clone(&first_finished),
        },
        async |txn, _effects| skew(txn, 2, 1).await,
    );
    let second = with_transaction_effects(
        &db,
        Signal {
            outcome: Arc::clone(&second_outcome),
            finished: Arc::new(Notify::new()),
        },
        async |txn, _effects| {
            skew(txn, 1, 2).await?;
            // Commit only after the first transaction has committed.
            phase.enter("second waiting for the first commit");
            first_finished.notified().await;
            Ok::<_, DbError>(())
        },
    );
    let Ok((first, second)) =
        tokio::time::timeout(COORDINATION_TIMEOUT, async { tokio::join!(first, second) }).await
    else {
        panic!(
            "write skew scenario timed out in phase: {}",
            phase.current()
        );
    };

    let first_outcome = first_outcome.lock().expect("outcome lock").take();
    let second_outcome = second_outcome.lock().expect("outcome lock").take();
    first.expect("the first committer should win");
    assert_eq!(first_outcome, Some(TransactionOutcome::Committed));

    let error = second.expect_err("the second committer must be cancelled");
    assert_eq!(
        error.database_error_kind(),
        Some(DatabaseErrorKind::SerializationFailure),
        "{error:?}"
    );
    assert!(
        (error.kind() == aster_forge_db::DbErrorKind::RolledBack),
        "a serialization failure proves the rollback: {error:?}"
    );
    assert_eq!(second_outcome, Some(TransactionOutcome::RolledBack));

    db.close().await.expect("pool should close");
    database.cleanup().await;
}
