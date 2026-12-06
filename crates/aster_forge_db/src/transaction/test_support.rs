//! Test support: make a real transaction's COMMIT fail.
//!
//! Products test their [`super::TransactionEffects`] and error handling for a
//! commit whose outcome is unknown. Wrapping the connection would change the
//! transaction type that repositories accept, so the failure is injected
//! through the database instead: [`fail_commit`] records a row that violates a
//! deferred foreign key, and the server rejects the COMMIT.
//!
//! On `SQLite` the rejected COMMIT leaves the transaction open; the driver
//! rolls it back when the failed transaction is dropped. On `PostgreSQL` the
//! server aborts it. Either way nothing persists, but a commit error alone
//! proves nothing about that to the client, so Forge reports
//! [`crate::DbError::CommitOutcomeUnknown`] and effects see
//! [`super::TransactionOutcome::CommitOutcomeUnknown`]. Tests must therefore
//! assert the reported outcome and the effects, not that the writes persisted.

use crate::ExecuteSql as _;
use crate::{DbError, Result};
use sea_orm::{ConnectionTrait, DatabaseBackend};

const PARENT_TABLE: &str = "forge_commit_failure_parent";
const CHILD_TABLE: &str = "forge_commit_failure_child";
const CONSTRAINT: &str = "forge_commit_failure_fk";

/// Makes the COMMIT of the transaction `txn` belongs to fail.
///
/// Call it once inside the transaction callback, before it returns `Ok`. Uses
/// session-local temporary tables that are created inside the transaction and
/// disappear with its rollback, so the product schema is untouched. A table
/// left behind under the same name is reported as an error rather than reused.
///
/// Supported on `SQLite` (with `PRAGMA foreign_keys=ON`, which Forge's
/// `connect` sets) and `PostgreSQL`.
///
/// # Errors
///
/// Returns an error on `MySQL`, which has no deferred constraints, when
/// `SQLite` foreign keys are disabled (the commit would succeed), or when a
/// statement fails.
pub async fn fail_commit<C: ConnectionTrait>(txn: &C) -> Result<()> {
    let statements: &[String] = match txn.get_database_backend() {
        DatabaseBackend::Sqlite => {
            ensure_sqlite_foreign_keys(txn).await?;
            &[
                format!("CREATE TEMP TABLE {PARENT_TABLE} (id INTEGER PRIMARY KEY)"),
                format!(
                    "CREATE TEMP TABLE {CHILD_TABLE} (parent_id INTEGER \
                     REFERENCES {PARENT_TABLE}(id) DEFERRABLE INITIALLY DEFERRED)"
                ),
                format!("INSERT INTO {CHILD_TABLE} (parent_id) VALUES (-1)"),
            ]
        }
        DatabaseBackend::Postgres => &[
            format!("CREATE TEMP TABLE {PARENT_TABLE} (id BIGINT PRIMARY KEY)"),
            format!(
                "CREATE TEMP TABLE {CHILD_TABLE} (parent_id BIGINT CONSTRAINT {CONSTRAINT} \
                 REFERENCES {PARENT_TABLE}(id) DEFERRABLE INITIALLY DEFERRED)"
            ),
            // A caller's `SET CONSTRAINTS ALL IMMEDIATE` also covers constraints
            // created later; defer only the injected one so the violation
            // still surfaces at COMMIT.
            format!("SET CONSTRAINTS {CONSTRAINT} DEFERRED"),
            format!("INSERT INTO {CHILD_TABLE} (parent_id) VALUES (-1)"),
        ],
        backend => {
            return Err(DbError::database_operation(format!(
                "commit failure injection is not supported on {backend:?}: \
                 it has no deferred constraints"
            )));
        }
    };
    for statement in statements {
        txn.execute_sql(statement).await.map_err(|error| {
            super::database_operation_with_context(&error, "arm commit failure")
        })?;
    }
    Ok(())
}

async fn ensure_sqlite_foreign_keys<C: ConnectionTrait>(txn: &C) -> Result<()> {
    let enabled = txn
        .query_one_raw(sea_orm::Statement::from_string(
            DatabaseBackend::Sqlite,
            "PRAGMA foreign_keys",
        ))
        .await
        .map_err(|error| super::database_operation_with_context(&error, "read foreign_keys"))?
        .and_then(|row| row.try_get_by_index::<i64>(0).ok())
        == Some(1);
    if enabled {
        Ok(())
    } else {
        Err(DbError::database_operation(
            "commit failure injection needs PRAGMA foreign_keys=ON on the connection",
        ))
    }
}
