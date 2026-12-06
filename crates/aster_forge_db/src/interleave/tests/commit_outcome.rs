//! Pause points compose with `fail_commit`: an unknown commit outcome followed
//! by a concurrent write before the operation reconciles.

use super::super::Scenario;
use crate::DbError;
use crate::ExecuteSql as _;
use crate::connection::{Database, DatabaseConfig};
use crate::transaction::test_support::fail_commit;
use crate::transaction::{TransactionEffects, TransactionOutcome, with_effects, with_transaction};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};
use std::sync::{Arc, Mutex};

/// Records the outcome each `finish` call received.
#[derive(Clone, Default)]
struct Outcomes(Arc<Mutex<Vec<TransactionOutcome>>>);

impl TransactionEffects for Outcomes {
    async fn finish(self, outcome: TransactionOutcome) {
        self.0.lock().expect("outcomes lock").push(outcome);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Reconciled {
    Committed,
    LostTo(Option<String>),
}

async fn claims_db() -> DatabaseConnection {
    let db = Database::connect(&DatabaseConfig {
        url: "sqlite::memory:".into(),
        pool_size: 1,
        retry_count: 0,
    })
    .open()
    .await
    .expect("sqlite memory database should connect")
    .writer()
    .clone();
    db.execute_sql("CREATE TABLE claims (id INTEGER PRIMARY KEY, token TEXT NOT NULL);")
        .await
        .expect("schema should be created");
    db
}

async fn claim_token(db: &DatabaseConnection) -> Option<String> {
    db.query_one_raw(Statement::from_string(
        DbBackend::Sqlite,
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

/// Claims row 1 with `token`; when the commit outcome is unknown, re-reads the
/// row and decides by the token whether its own write won.
async fn claim_and_reconcile(
    db: DatabaseConnection,
    effects: Outcomes,
    token: &'static str,
) -> Result<Reconciled, DbError> {
    let claimed = with_effects(&db, effects, async |txn, _effects| {
        insert_claim(txn, token).await?;
        fail_commit(txn).await
    })
    .await;
    match claimed {
        Ok(()) => Ok(Reconciled::Committed),
        Err(error) if error.commit_outcome_is_unknown() => {
            crate::pause_point!("claim.before_reconcile");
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

#[tokio::test]
async fn reconcile_after_unknown_commit_sees_the_write_that_landed_meanwhile() {
    let db = claims_db().await;
    let effects = Outcomes::default();
    let scenario = Scenario::new();
    let before_reconcile = scenario.arm("claim.before_reconcile").expect("arm");

    // A's commit fails with an unknown outcome; A stops before reconciling.
    let a = scenario.spawn(
        "a",
        claim_and_reconcile(db.clone(), effects.clone(), "token-a"),
    );
    let a_paused = before_reconcile.reached().await.expect("a lost its commit");
    assert_eq!(
        *effects.0.lock().expect("outcomes lock"),
        [TransactionOutcome::CommitOutcomeUnknown]
    );

    // B claims the same row and commits.
    let b_db = db.clone();
    scenario
        .spawn("b", async move {
            with_transaction(&b_db, async |txn| insert_claim(txn, "token-b").await).await
        })
        .join()
        .await
        .expect("b finishes")
        .expect("b commits");

    // A finds the row taken by B's token, not its own.
    a_paused.release();
    assert_eq!(
        a.join().await.expect("a finishes").expect("a reconciles"),
        Reconciled::LostTo(Some("token-b".to_owned()))
    );
}
