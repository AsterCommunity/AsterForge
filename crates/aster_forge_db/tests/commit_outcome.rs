//! Commit outcomes on `PostgreSQL` (#575): a deferred key or unique constraint that fails at
//! `COMMIT` is a known rollback, and `fail_commit` (which ends the session in the middle of
//! `COMMIT`) is an unknown outcome that effects see, that a retry never replays, and that a
//! reconciling read can resolve. The `SQLite` side is in the crate's unit tests; `MySQL` has no
//! deferred constraints, and `fail_commit` refuses it (`tests/transaction_backends.rs`).

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]
#![cfg(feature = "database-container-tests")]

use std::sync::{Arc, Mutex, OnceLock};

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::retry::RetryConfig;
use aster_forge_db::testing::commit_failure::fail_commit;
use aster_forge_db::testing::interleave::Scenario;
use aster_forge_db::transaction::{
    Attempt, TransactionEffects, TransactionOutcome, with_transaction, with_transaction_effects,
    with_transaction_effects_retrying,
};
use aster_forge_db::{DatabaseConfig, DatabaseErrorKind, DbError};
use aster_forge_test::{postgres::PostgresTestContainer, suite::TestContainerSuite};
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};

fn suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("asterforge-db-commit-outcome"))
}

async fn pool(url: &str) -> DatabaseConnection {
    (DatabaseConfig {
        url: url.into(),
        pool_size: 4,
        retry_count: 0,
    })
    .opener()
    .open()
    .await
    .expect("test database should connect")
    .writer()
    .clone()
}

/// The outcome each `finish` received, with the items the transaction recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Finished {
    items: Vec<i64>,
    outcome: TransactionOutcome,
}

struct Recorder {
    items: Vec<i64>,
    sink: Arc<Mutex<Vec<Finished>>>,
}

impl Recorder {
    fn new(sink: &Arc<Mutex<Vec<Finished>>>) -> Self {
        Self {
            items: Vec::new(),
            sink: Arc::clone(sink),
        }
    }
}

impl TransactionEffects for Recorder {
    async fn finish(self, outcome: TransactionOutcome) {
        self.sink.lock().expect("sink").push(Finished {
            items: self.items,
            outcome,
        });
    }
}

fn finished(sink: &Arc<Mutex<Vec<Finished>>>) -> Vec<Finished> {
    std::mem::take(&mut *sink.lock().expect("sink"))
}

async fn rows<C: ConnectionTrait>(db: &C, table: &str) -> Vec<i64> {
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT id FROM {table} ORDER BY id"),
    ))
    .await
    .expect("rows")
    .into_iter()
    .map(|row| row.try_get_by_index(0).expect("id"))
    .collect()
}

async fn insert<C: ConnectionTrait>(
    txn: &C,
    effects: &mut Recorder,
    id: i64,
) -> Result<(), DbError> {
    txn.execute_sql(&format!("INSERT INTO items (id) VALUES ({id})"))
        .await?;
    effects.items.push(id);
    Ok(())
}

/// A deferred foreign key and a deferred unique constraint that fail at `COMMIT` are known
/// rollbacks: the error keeps its kind, effects see `RolledBack`, and nothing persists.
async fn deferred_constraints_are_known_rollbacks(db: &DatabaseConnection) {
    for (sql, kind) in [
        (
            "INSERT INTO children (id, parent_id) VALUES (1, 99)",
            DatabaseErrorKind::ForeignKeyConstraint,
        ),
        (
            "INSERT INTO uniques (id, code) VALUES (1, 7), (2, 7)",
            DatabaseErrorKind::UniqueConstraint,
        ),
    ] {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let error = with_transaction_effects(db, Recorder::new(&sink), async |txn, effects| {
            insert(txn, effects, 10).await?;
            txn.execute_sql(sql).await?;
            Ok::<_, DbError>(())
        })
        .await
        .expect_err("the deferred constraint fails the commit");
        assert_eq!(
            error.kind(),
            aster_forge_db::DbErrorKind::RolledBack,
            "{kind:?}: {error:?}"
        );
        assert!(matches!(error, DbError::Driver(_)), "{kind:?}: {error:?}");
        assert_eq!(error.database_error_kind(), Some(kind));
        assert_eq!(
            finished(&sink),
            [Finished {
                items: vec![10],
                outcome: TransactionOutcome::RolledBack
            }]
        );
        assert!(
            rows(db, "items").await.is_empty(),
            "{kind:?}: nothing persisted"
        );
    }
}

/// `fail_commit` ends the session during `COMMIT`: an unknown outcome, twice in a row, after
/// which the pool hands out a fresh connection and a later transaction commits.
async fn injected_commit_failure_is_unknown_and_can_repeat(db: &DatabaseConnection) {
    for id in 1..=2 {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let error = with_transaction_effects(db, Recorder::new(&sink), async |txn, effects| {
            insert(txn, effects, id).await?;
            fail_commit(txn).await
        })
        .await
        .expect_err("the injected commit failure surfaces");
        assert!(
            matches!(error, DbError::CommitOutcomeUnknown(_)),
            "{error:?}"
        );
        assert_eq!(
            error.database_error_kind(),
            Some(DatabaseErrorKind::ConnectionLost)
        );
        assert_eq!(
            finished(&sink),
            [Finished {
                items: vec![id],
                outcome: TransactionOutcome::CommitOutcomeUnknown
            }]
        );
    }
    assert!(
        rows(db, "items").await.is_empty(),
        "the server never committed"
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    with_transaction_effects(db, Recorder::new(&sink), async |txn, effects| {
        insert(txn, effects, 9).await
    })
    .await
    .expect("a later transaction commits normally");
    assert_eq!(rows(db, "items").await, [9]);
    db.execute_sql("DELETE FROM items").await.expect("cleanup");
}

/// A retry never replays a transaction whose commit may have succeeded.
async fn retry_never_replays_an_unknown_commit(db: &DatabaseConnection) {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let mut attempts = 0;
    let error = with_transaction_effects_retrying(
        db,
        &RetryConfig {
            max_retries: 3,
            base_delay: std::time::Duration::from_millis(0),
            max_delay: std::time::Duration::from_millis(0),
            deadline: None,
        },
        || Recorder::new(&sink),
        |Attempt { txn, effects, .. }| {
            attempts += 1;
            let id = attempts;
            Box::pin(async move {
                insert(txn, effects, id).await?;
                fail_commit(txn).await
            })
        },
        |_| true,
    )
    .await
    .expect_err("the commit fails");
    assert_eq!(
        error.kind(),
        aster_forge_db::DbErrorKind::OutcomeUnknown,
        "{error:?}"
    );
    assert_eq!(
        attempts, 1,
        "a transaction that may have committed is not replayed"
    );
    assert_eq!(
        finished(&sink),
        [Finished {
            items: vec![1],
            outcome: TransactionOutcome::CommitOutcomeUnknown
        }]
    );
}

#[derive(Debug, PartialEq, Eq)]
enum Reconciled {
    Committed,
    LostTo(Option<String>),
}

async fn claim_token(db: &DatabaseConnection) -> Option<String> {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        "SELECT token FROM claims WHERE id = 1",
    ))
    .await
    .expect("claim query")
    .map(|row| row.try_get_by_index(0).expect("token"))
}

async fn insert_claim<C: ConnectionTrait>(txn: &C, token: &str) -> Result<(), DbError> {
    txn.execute_sql(&format!(
        "INSERT INTO claims (id, token) VALUES (1, '{token}')"
    ))
    .await?;
    Ok(())
}

/// Claims row 1 with `token`; when the commit outcome is unknown, re-reads the row and decides
/// by the token whether its own write won.
async fn claim_and_reconcile(
    db: DatabaseConnection,
    sink: Arc<Mutex<Vec<Finished>>>,
    token: &'static str,
) -> Result<Reconciled, DbError> {
    let claimed = with_transaction_effects(&db, Recorder::new(&sink), async |txn, _effects| {
        insert_claim(txn, token).await?;
        fail_commit(txn).await
    })
    .await;
    match claimed {
        Ok(()) => Ok(Reconciled::Committed),
        Err(error) if (error.kind() == aster_forge_db::DbErrorKind::OutcomeUnknown) => {
            aster_forge_db::pause_point!("claim.before_reconcile");
            let current = claim_token(&db).await;
            Ok(if current.as_deref() == Some(token) {
                Reconciled::Committed
            } else {
                Reconciled::LostTo(current)
            })
        }
        Err(error) => Err(error),
    }
}

/// Pause points compose with `fail_commit`: A's commit outcome is unknown, B claims the row
/// meanwhile, and A's reconciling read finds B's token, not its own.
async fn reconcile_after_unknown_commit_sees_the_write_that_landed_meanwhile(
    db: &DatabaseConnection,
) {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let scenario = Scenario::new();
    let before_reconcile = scenario.arm("claim.before_reconcile").expect("arm");

    let a = scenario.spawn(
        "a",
        claim_and_reconcile(db.clone(), Arc::clone(&sink), "token-a"),
    );
    let a_paused = before_reconcile.reached().await.expect("a lost its commit");
    assert_eq!(
        finished(&sink),
        [Finished {
            items: Vec::new(),
            outcome: TransactionOutcome::CommitOutcomeUnknown
        }]
    );

    let b_db = db.clone();
    scenario
        .spawn("b", async move {
            with_transaction(&b_db, async |txn| insert_claim(txn, "token-b").await).await
        })
        .join()
        .await
        .expect("b finishes")
        .expect("b commits");

    a_paused.release();
    assert_eq!(
        a.join().await.expect("a finishes").expect("a reconciles"),
        Reconciled::LostTo(Some("token-b".to_owned()))
    );
}

#[tokio::test]
async fn postgres_commit_outcomes() {
    let container = PostgresTestContainer::start(suite()).await;
    let database = container.create_database("commit_outcome").await;
    let db = pool(database.url()).await;
    for table in [
        "CREATE TABLE items (id BIGINT PRIMARY KEY)",
        "CREATE TABLE parents (id BIGINT PRIMARY KEY)",
        "CREATE TABLE children (id BIGINT PRIMARY KEY, parent_id BIGINT \
         REFERENCES parents (id) DEFERRABLE INITIALLY DEFERRED)",
        "CREATE TABLE uniques (id BIGINT PRIMARY KEY, code BIGINT, \
         CONSTRAINT uniques_code UNIQUE (code) DEFERRABLE INITIALLY DEFERRED)",
        "CREATE TABLE claims (id BIGINT PRIMARY KEY, token TEXT NOT NULL)",
    ] {
        db.execute_sql(table).await.expect("schema");
    }

    deferred_constraints_are_known_rollbacks(&db).await;
    injected_commit_failure_is_unknown_and_can_repeat(&db).await;
    retry_never_replays_an_unknown_commit(&db).await;
    reconcile_after_unknown_commit_sees_the_write_that_landed_meanwhile(&db).await;

    db.close().await.expect("pool should close");
    database.cleanup().await;
}
