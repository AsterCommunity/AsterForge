//! Commit failures are reported as unknown unless the backend proves the transaction did not
//! commit (#575 for an integrity constraint checked at `COMMIT`).

use super::super::{
    TransactionOutcome, commit, commit_error, commit_outcome_known_rolled_back, driver_error,
    run_transaction, with_transaction,
};
use super::rollback_failure::FAILING_COMMIT;
use super::sqlite_db;
use crate::ExecuteSql as _;
use crate::testing::commit_failure::{fail_commit, fail_commit_supported};
use crate::{DatabaseErrorKind, DbError, DriverError, DriverStage};
use sea_orm::{ConnectionTrait as _, DatabaseBackend, DatabaseConnection, TransactionTrait};

const DEFERRED_FK_SCHEMA: &str = "PRAGMA foreign_keys = ON; \
     CREATE TABLE parent (id INTEGER PRIMARY KEY); \
     CREATE TABLE child (id INTEGER PRIMARY KEY, \
         parent_id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);";

/// `SQLite` checks deferred foreign keys at COMMIT, so the commit itself fails with a constraint
/// error. The transaction stays open, and its drop rolls it back: a known rollback (#575).
async fn deferred_fk_db() -> DatabaseConnection {
    let db = sqlite_db().await;
    db.execute_sql(DEFERRED_FK_SCHEMA)
        .await
        .expect("deferred FK schema should be created");
    db
}

/// What each backend proves about a failed `COMMIT` (#575): a deadlock or serialization failure
/// is a rollback everywhere; an integrity constraint at `COMMIT` is one on `PostgreSQL` and
/// `SQLite`, never on `MySQL` (which has no deferred constraints); nothing else is.
#[test]
fn each_backend_proves_a_rollback_only_where_it_guarantees_one() {
    use sea_orm::DatabaseBackend::{MySql, Postgres, Sqlite};
    for backend in [Postgres, MySql, Sqlite] {
        for kind in [
            DatabaseErrorKind::Deadlock,
            DatabaseErrorKind::SerializationFailure,
        ] {
            assert!(
                commit_outcome_known_rolled_back(backend, Some(kind)),
                "{backend:?} {kind:?}"
            );
        }
        for kind in [
            DatabaseErrorKind::UniqueConstraint,
            DatabaseErrorKind::ForeignKeyConstraint,
            DatabaseErrorKind::IntegrityConstraint,
        ] {
            assert_eq!(
                commit_outcome_known_rolled_back(backend, Some(kind)),
                backend != MySql,
                "{backend:?} {kind:?}"
            );
        }
        for kind in [
            DatabaseErrorKind::LockTimeout,
            // The connection broke after COMMIT was sent: the server may have committed.
            DatabaseErrorKind::ConnectionLost,
            DatabaseErrorKind::ReadOnly,
            DatabaseErrorKind::QueryCancelled,
        ] {
            assert!(
                !commit_outcome_known_rolled_back(backend, Some(kind)),
                "{backend:?} {kind:?}"
            );
        }
        assert!(
            !commit_outcome_known_rolled_back(backend, None),
            "{backend:?}"
        );
        let unclassified = commit_error(
            backend,
            DriverError::new(
                DriverStage::Commit,
                sea_orm::DbErr::Custom("commit".to_owned()),
            ),
        );
        assert_eq!(unclassified.kind(), crate::DbErrorKind::OutcomeUnknown);
        assert_eq!(unclassified.database_error_kind(), None);
    }
}

/// A lost connection on `COMMIT` is an unknown outcome that keeps its kind.
#[test]
fn a_lost_commit_keeps_its_kind() {
    let lost = sea_orm::DbErr::Exec(sea_orm::RuntimeErr::SqlxError(std::sync::Arc::new(
        sea_orm::sqlx::Error::Io(std::io::ErrorKind::BrokenPipe.into()),
    )));
    let error = commit_error(
        sea_orm::DatabaseBackend::Postgres,
        DriverError::new(DriverStage::Commit, lost),
    );
    let DbError::CommitOutcomeUnknown(driver) = &error else {
        panic!("expected an unknown outcome, got {error:?}");
    };
    assert_eq!(driver.stage(), DriverStage::Commit);
    assert_eq!(driver.kind(), Some(DatabaseErrorKind::ConnectionLost));
    assert!(!error.is_retryable());
}

/// A connection failure at the boundary (`BEGIN` could not connect, or the pool handed out no
/// connection in time) ran no statement: it is the retryable connect stage, as `DbError::from`
/// maps it. Any other boundary failure keeps its stage and is not retryable.
#[test]
fn a_connection_failure_at_the_boundary_is_a_connection_error() {
    let refused = sea_orm::DbErr::Conn(sea_orm::RuntimeErr::Internal("refused".to_owned()));
    let timed_out = sea_orm::DbErr::ConnectionAcquire(sea_orm::ConnAcquireErr::Timeout);
    for failure in [refused, timed_out] {
        let error = driver_error(DriverStage::Begin, failure);
        assert!(
            matches!(&error, DbError::Driver(driver) if driver.stage() == DriverStage::Connect),
            "{error:?}"
        );
        assert!(error.is_retryable());
    }
    let custom = sea_orm::DbErr::Custom("rollback refused".to_owned());
    let error = driver_error(DriverStage::Rollback, custom);
    assert!(
        matches!(&error, DbError::Driver(driver) if driver.stage() == DriverStage::Rollback),
        "{error:?}"
    );
    assert_eq!(error.to_string(), "database rollback failed (custom error)");
    assert!(!error.is_retryable());
}

#[test]
fn outcome_predicates_separate_idempotent_and_irreversible_follow_ups() {
    assert!(TransactionOutcome::Committed.is_committed());
    assert!(TransactionOutcome::Committed.may_have_committed());
    assert!(!TransactionOutcome::CommitOutcomeUnknown.is_committed());
    assert!(TransactionOutcome::CommitOutcomeUnknown.may_have_committed());
    assert!(!TransactionOutcome::RolledBack.is_committed());
    assert!(!TransactionOutcome::RolledBack.may_have_committed());
}

/// A deferred foreign key that fails at `COMMIT` is a known rollback on `SQLite`: the error keeps
/// its kind, nothing persists, and the connection's transaction really ended (the next write
/// transaction on the one writer connection begins and commits).
#[tokio::test]
async fn with_transaction_reports_a_deferred_key_failure_as_a_rollback() {
    let db = deferred_fk_db().await;
    let error = with_transaction(&db, async |txn| {
        txn.execute_sql("INSERT INTO parent VALUES (7)")
            .await
            .map_err(DbError::from)?;
        txn.execute_sql("INSERT INTO child VALUES (1, 99)")
            .await
            .map_err(DbError::from)?;
        Ok::<_, DbError>(())
    })
    .await
    .expect_err("the deferred constraint must fail the commit");

    assert_eq!(error.kind(), crate::DbErrorKind::RolledBack, "{error:?}");
    assert!(matches!(error, DbError::Driver(_)), "{error:?}");
    assert_eq!(
        error.database_error_kind(),
        Some(DatabaseErrorKind::ForeignKeyConstraint)
    );
    with_transaction(&db, async |txn| {
        txn.execute_sql("INSERT INTO parent VALUES (8)")
            .await
            .map_err(DbError::from)
    })
    .await
    .expect("the failed transaction ended, so a new one begins and commits");
    assert_eq!(
        parents(&db).await,
        [8],
        "the failed transaction's parent row is gone"
    );
}

#[tokio::test]
async fn manual_commit_reports_a_deferred_key_failure_as_a_rollback() {
    let db = deferred_fk_db().await;
    #[expect(
        clippy::disallowed_methods,
        reason = "drives the manual begin/commit pair that products may still use"
    )]
    let txn = db.begin().await.expect("transaction should begin");
    txn.execute_sql("INSERT INTO child VALUES (1, 99)")
        .await
        .expect("a deferred constraint is not checked per statement");

    let error = commit(txn)
        .await
        .expect_err("the deferred constraint must fail the commit");
    assert_eq!(error.kind(), crate::DbErrorKind::RolledBack, "{error:?}");
    assert_eq!(
        error.database_error_kind(),
        Some(DatabaseErrorKind::ForeignKeyConstraint)
    );
}

/// Only `PostgreSQL` can inject an unknown `COMMIT` outcome; the predicate agrees with
/// [`fail_commit`]'s backend check (#575, #987).
#[test]
fn fail_commit_is_supported_only_on_postgres() {
    assert!(fail_commit_supported(DatabaseBackend::Postgres));
    assert!(!fail_commit_supported(DatabaseBackend::Sqlite));
    assert!(!fail_commit_supported(DatabaseBackend::MySql));
}

/// `fail_commit` refuses `SQLite`: it can't make a `COMMIT`'s outcome unknown there (#575).
#[tokio::test]
async fn commit_failure_injection_refuses_sqlite() {
    let db = deferred_fk_db().await;
    let error = with_transaction(&db, async |txn| fail_commit(txn).await)
        .await
        .expect_err("injection is PostgreSQL only");
    assert!(error.to_string().contains("not supported"), "{error}");
    assert_eq!(error.kind(), crate::DbErrorKind::RolledBack);
}

async fn parents(db: &DatabaseConnection) -> Vec<i64> {
    db.query_all_raw(sea_orm::Statement::from_string(
        sea_orm::DatabaseBackend::Sqlite,
        "SELECT id FROM parent ORDER BY id",
    ))
    .await
    .expect("parents")
    .into_iter()
    .map(|row| row.try_get_by_index(0).expect("id"))
    .collect()
}

#[tokio::test]
async fn boundary_outcome_matches_each_way_a_transaction_ends() {
    // Committed.
    let db = deferred_fk_db().await;
    let (result, outcome) = run_transaction(&db, 0, async |txn| {
        txn.execute_sql("INSERT INTO parent VALUES (1)")
            .await
            .map_err(DbError::from)
    })
    .await;
    assert!(result.is_ok());
    assert_eq!(outcome, TransactionOutcome::Committed);

    // Callback failure rolls back.
    let (result, outcome) = run_transaction(&db, 0, async |_txn| {
        Err::<(), _>(DbError::from(sea_orm::DbErr::Custom(
            "callback failed".to_owned(),
        )))
    })
    .await;
    assert!(result.is_err());
    assert_eq!(outcome, TransactionOutcome::RolledBack);

    // A deferred key that fails at COMMIT is a known rollback on SQLite (#575).
    let (result, outcome) = run_transaction(&db, 0, async |txn| {
        txn.execute_sql("INSERT INTO child VALUES (1, 99)")
            .await
            .map_err(DbError::from)
    })
    .await;
    assert!(result.is_err_and(|error| error.kind() == crate::DbErrorKind::RolledBack));
    assert_eq!(outcome, TransactionOutcome::RolledBack);

    // An unclassified commit failure (connection lost) is unknown too.
    let (result, outcome) =
        run_transaction(&FAILING_COMMIT, 0, async |_txn| Ok::<_, DbError>(())).await;
    assert!(result.is_err_and(|error| error.kind() == crate::DbErrorKind::OutcomeUnknown));
    assert_eq!(outcome, TransactionOutcome::CommitOutcomeUnknown);

    // Begin failure never started a transaction.
    db.close_by_ref().await.expect("pool should close");
    let (result, outcome) = run_transaction(&db, 0, async |_txn| Ok::<_, DbError>(())).await;
    assert!(result.is_err_and(|error| error.kind() == crate::DbErrorKind::Unavailable));
    assert_eq!(outcome, TransactionOutcome::RolledBack);
}
