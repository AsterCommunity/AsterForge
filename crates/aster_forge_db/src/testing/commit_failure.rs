//! Test support: make a real transaction's COMMIT end with an unknown outcome.
//!
//! Products test their [`crate::transaction::TransactionEffects`] and error handling for a
//! commit whose outcome is unknown. Wrapping the connection would change the
//! transaction type that repositories accept, so the failure is injected
//! through the database instead: [`fail_commit`] adds a deferred constraint
//! trigger that ends the transaction's own server session while `COMMIT` runs.
//! The client sees its connection close in the middle of `COMMIT`, the one
//! failure that leaves the outcome unknown, so Forge reports
//! [`crate::DbError::CommitOutcomeUnknown`] and effects see
//! [`crate::transaction::TransactionOutcome::CommitOutcomeUnknown`]. The server ends the
//! session before the commit record, so nothing persists; tests assert the
//! reported outcome and the effects, not that the writes persisted.
//!
//! **`PostgreSQL`-only test seam (#575, #987).** A constraint that fails at `COMMIT` no longer
//! serves: on `PostgreSQL` and `SQLite` it is a known rollback, and the crate's own
//! `commit_outcome_known_rolled_back` behavior depends on that being a rollback. `SQLite` and
//! `MySQL` have no way to drop a `COMMIT` from inside the transaction, so tests of an unknown
//! outcome run on `PostgreSQL`; [`fail_commit_supported`] tells a product test whether the
//! backend under test can reproduce the ending, so it does not have to match on the backend
//! itself.

use crate::ExecuteSql as _;
use crate::{DbError, DriverStage, Result};
use sea_orm::{DatabaseBackend, DbErr};

use crate::transaction::InTransaction;

const TABLE: &str = "forge_commit_failure";
const TRIGGER: &str = "forge_commit_failure_trigger";

/// Whether [`fail_commit`] can inject an unknown `COMMIT` outcome on `backend`.
///
/// `true` only for `PostgreSQL`, the one backend that can end the transaction's own session
/// while `COMMIT` runs (#575, #987). A product test that covers several transaction endings uses
/// this to keep its unknown-outcome case on `PostgreSQL` and still run the others everywhere.
#[must_use]
pub const fn fail_commit_supported(backend: DatabaseBackend) -> bool {
    matches!(backend, DatabaseBackend::Postgres)
}

/// Makes the COMMIT of the transaction `txn` belongs to end with an unknown outcome.
///
/// PostgreSQL-only test seam: check [`fail_commit_supported`] first when a test also runs on
/// `SQLite` or `MySQL` (#575, #987). Call it once inside the transaction callback, before it
/// returns `Ok`. It creates a temporary table, a temporary trigger function and a deferred
/// constraint trigger, inside the transaction, and inserts one row: at `COMMIT` the trigger runs
/// `pg_terminate_backend(pg_backend_pid())`. The session ends, so its temporary objects go with
/// it and the product schema is untouched. The connection is gone afterwards; the pool replaces
/// it.
///
/// # Errors
///
/// Returns an error on `SQLite` and `MySQL`, where [`fail_commit_supported`] is `false`, and when
/// a statement fails.
pub async fn fail_commit(txn: &impl InTransaction) -> Result<()> {
    let backend = txn.get_database_backend();
    if !fail_commit_supported(backend) {
        return Err(DbError::from(DbErr::BackendNotSupported {
            db: if backend == DatabaseBackend::MySql {
                "MySQL"
            } else {
                "SQLite"
            },
            ctx: "commit failure injection: PostgreSQL only (#575)",
        }));
    }
    let statements = [
        format!("CREATE TEMP TABLE {TABLE} (id BIGINT)"),
        "CREATE FUNCTION pg_temp.forge_commit_failure() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN PERFORM pg_terminate_backend(pg_backend_pid()); RETURN NULL; END $$"
            .to_owned(),
        format!(
            "CREATE CONSTRAINT TRIGGER {TRIGGER} AFTER INSERT ON {TABLE} \
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW \
             EXECUTE FUNCTION pg_temp.forge_commit_failure()"
        ),
        // A caller's `SET CONSTRAINTS ALL IMMEDIATE` also covers constraints created later;
        // defer only the injected one so the trigger still runs at COMMIT.
        format!("SET CONSTRAINTS {TRIGGER} DEFERRED"),
        format!("INSERT INTO {TABLE} (id) VALUES (1)"),
    ];
    for statement in &statements {
        txn.execute_sql(statement).await.map_err(|error| {
            DbError::Driver(crate::DriverError::new(DriverStage::Operation, error))
        })?;
    }
    Ok(())
}
