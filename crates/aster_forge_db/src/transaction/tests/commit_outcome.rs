//! Commit failures are reported as unknown unless the driver proves a rollback.

use super::super::{
    TransactionOutcome, commit, commit_error_from_kind, database_operation_with_context,
    run_transaction, with_transaction,
};
use super::rollback_failure::FAILING_COMMIT;
use super::sqlite_db;
use crate::{DatabaseErrorKind, DbError};
use sea_orm::{ConnectionTrait, DatabaseConnection, TransactionTrait};

const DEFERRED_FK_SCHEMA: &str = "PRAGMA foreign_keys = ON; \
     CREATE TABLE parent (id INTEGER PRIMARY KEY); \
     CREATE TABLE child (id INTEGER PRIMARY KEY, \
         parent_id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);";

/// `SQLite` checks deferred foreign keys at COMMIT, so the commit itself fails
/// with a constraint error that carries no rollback guarantee.
async fn deferred_fk_db() -> DatabaseConnection {
    let db = sqlite_db().await;
    db.execute_unprepared(DEFERRED_FK_SCHEMA)
        .await
        .expect("deferred FK schema should be created");
    db
}

#[test]
fn only_deadlock_and_serialization_failures_prove_a_rollback() {
    for kind in [
        DatabaseErrorKind::Deadlock,
        DatabaseErrorKind::SerializationFailure,
    ] {
        let error = commit_error_from_kind("commit".into(), Some(kind));
        assert!(!error.commit_outcome_is_unknown(), "{kind:?}");
        assert_eq!(error.database_error_kind(), Some(kind));
    }
    for kind in [
        DatabaseErrorKind::LockTimeout,
        DatabaseErrorKind::UniqueConstraint,
        DatabaseErrorKind::ForeignKeyConstraint,
        // The connection broke after COMMIT was sent: the server may have committed.
        DatabaseErrorKind::ConnectionLost,
    ] {
        let error = commit_error_from_kind("commit".into(), Some(kind));
        assert!(error.commit_outcome_is_unknown(), "{kind:?}");
        // The classification is preserved for diagnostics and retry policy.
        assert_eq!(error.database_error_kind(), Some(kind));
    }
    let unclassified = commit_error_from_kind("commit".into(), None);
    assert!(unclassified.commit_outcome_is_unknown());
    assert_eq!(unclassified.database_error_kind(), None);
}

/// A connection failure at the boundary (`BEGIN` could not connect, or the pool handed out no
/// connection in time) ran no statement: it is
/// the retryable `DatabaseConnection`, as `DbError::from` maps it, and keeps its context. A lost
/// connection on a statement stays a classified operation error that is not retryable.
#[test]
fn a_connection_failure_at_the_boundary_is_a_connection_error() {
    let refused = sea_orm::DbErr::Conn(sea_orm::RuntimeErr::Internal("refused".to_owned()));
    let timed_out = sea_orm::DbErr::ConnectionAcquire(sea_orm::ConnAcquireErr::Timeout);
    for failure in [refused, timed_out] {
        let error = database_operation_with_context(&failure, "begin transaction");
        assert!(matches!(error, DbError::DatabaseConnection(_)), "{error:?}");
        assert!(error.is_retryable());
        assert!(error.to_string().contains("begin transaction: "), "{error}");
    }
    let custom = sea_orm::DbErr::Custom("rollback refused".to_owned());
    let error = database_operation_with_context(&custom, "rollback transaction");
    assert!(matches!(error, DbError::DatabaseOperation(_)), "{error:?}");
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

#[tokio::test]
async fn with_transaction_reports_an_unprovable_commit_failure_as_unknown() {
    let db = deferred_fk_db().await;
    let error = with_transaction(&db, async |txn| {
        txn.execute_unprepared("INSERT INTO child VALUES (1, 99)")
            .await
            .map_err(DbError::from)?;
        Ok::<_, DbError>(())
    })
    .await
    .expect_err("the deferred constraint must fail the commit");

    assert!(error.commit_outcome_is_unknown(), "{error:?}");
    assert_eq!(
        error.database_error_kind(),
        Some(DatabaseErrorKind::ForeignKeyConstraint)
    );
}

#[tokio::test]
async fn manual_commit_reports_an_unprovable_commit_failure_as_unknown() {
    let db = deferred_fk_db().await;
    #[expect(
        clippy::disallowed_methods,
        reason = "drives the manual begin/commit pair that products may still use"
    )]
    let txn = db.begin().await.expect("transaction should begin");
    txn.execute_unprepared("INSERT INTO child VALUES (1, 99)")
        .await
        .expect("a deferred constraint is not checked per statement");

    let error = commit(txn)
        .await
        .expect_err("the deferred constraint must fail the commit");
    assert!(error.commit_outcome_is_unknown(), "{error:?}");
}

#[tokio::test]
async fn boundary_outcome_matches_each_way_a_transaction_ends() {
    // Committed.
    let db = deferred_fk_db().await;
    let (result, outcome) = run_transaction(&db, 0, async |txn| {
        txn.execute_unprepared("INSERT INTO parent VALUES (1)")
            .await
            .map_err(DbError::from)
    })
    .await;
    assert!(result.is_ok());
    assert_eq!(outcome, TransactionOutcome::Committed);

    // Callback failure rolls back.
    let (result, outcome) = run_transaction(&db, 0, async |_txn| {
        Err::<(), _>(DbError::database_operation("callback failed"))
    })
    .await;
    assert!(result.is_err());
    assert_eq!(outcome, TransactionOutcome::RolledBack);

    // A commit failure without rollback evidence is unknown.
    let (result, outcome) = run_transaction(&db, 0, async |txn| {
        txn.execute_unprepared("INSERT INTO child VALUES (1, 99)")
            .await
            .map_err(DbError::from)
    })
    .await;
    assert!(result.is_err_and(|error| error.commit_outcome_is_unknown()));
    assert_eq!(outcome, TransactionOutcome::CommitOutcomeUnknown);

    // An unclassified commit failure (connection lost) is unknown too.
    let (result, outcome) =
        run_transaction(&FAILING_COMMIT, 0, async |_txn| Ok::<_, DbError>(())).await;
    assert!(result.is_err_and(|error| error.commit_outcome_is_unknown()));
    assert_eq!(outcome, TransactionOutcome::CommitOutcomeUnknown);

    // Begin failure never started a transaction.
    db.close_by_ref().await.expect("pool should close");
    let (result, outcome) = run_transaction(&db, 0, async |_txn| Ok::<_, DbError>(())).await;
    assert!(result.is_err_and(|error| !error.commit_outcome_is_unknown()));
    assert_eq!(outcome, TransactionOutcome::RolledBack);
}
