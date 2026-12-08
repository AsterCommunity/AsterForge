//! The `SQLite`-safe migration run.
//!
//! A product migration that rebuilds a table on `SQLite` (create the new table, copy, drop the
//! old one, rename) must run with foreign keys off, or dropping a parent table deletes or
//! detaches its children. `SQLite` ignores `PRAGMA foreign_keys` inside a transaction, so the
//! run turns them off on the connection before the migration lock's `BEGIN IMMEDIATE`, checks
//! `PRAGMA foreign_key_check` before the commit (rolling back on any violation), and restores the
//! connection's own setting on every path. The pragma is per connection: the writer pool must
//! hold exactly one, or the migration could run on a connection that still enforces them.

use std::future::Future;

use aster_forge_db::{DriverError, DriverStage};
use sea_orm_migration::sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement,
};

use super::ForgeMigrationsError;

/// A row `PRAGMA foreign_key_check` reported: a child row whose key has no parent row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignKeyViolation {
    /// The child table.
    pub table: String,
    /// The child row's rowid; `None` for a `WITHOUT ROWID` table.
    pub rowid: Option<i64>,
    /// The parent table the key refers to.
    pub parent: String,
    /// The index of the violated foreign key in `PRAGMA foreign_key_list(table)`.
    pub foreign_key: i64,
}

/// The violations [`ForgeMigrationsError::ForeignKeyViolations`] reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignKeyViolations {
    /// Every row `PRAGMA foreign_key_check` reported, in its order.
    pub violations: Vec<ForeignKeyViolation>,
}

/// Runs `run` with foreign keys off on `db`'s one connection, restoring them afterwards.
///
/// Refuses, before touching the connection, a pool that may hold more than one connection.
pub(super) async fn with_foreign_keys_off<T>(
    db: &DatabaseConnection,
    run: impl Future<Output = Result<T, ForgeMigrationsError>>,
) -> Result<T, ForgeMigrationsError> {
    match max_connections(db) {
        Some(1) => {}
        max_connections => {
            return Err(ForgeMigrationsError::SqliteWriterPool { max_connections });
        }
    }
    let enabled = foreign_keys_enabled(db).await?;
    if let Err(error) = set_foreign_keys(db, false).await {
        // The run fails with the configuration error; restoring is best effort.
        restore_after_failure(db, enabled).await;
        return Err(error);
    }
    let result = run.await;
    match (result, set_foreign_keys(db, enabled).await) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(restore)) => {
            log_restore_failure(&restore);
            Err(error)
        }
    }
}

async fn restore_after_failure(db: &DatabaseConnection, enabled: bool) {
    if let Err(restore) = set_foreign_keys(db, enabled).await {
        log_restore_failure(&restore);
    }
}

fn log_restore_failure(restore: &ForgeMigrationsError) {
    aster_forge_logging::warn!(
        error = restore as &dyn std::error::Error,
        "restoring the SQLite foreign-key setting after the migrations failed"
    );
}

/// The rows `PRAGMA foreign_key_check` reports on the migration transaction.
pub(super) async fn foreign_key_violations<C>(db: &C) -> Result<Vec<ForeignKeyViolation>, DbErr>
where
    C: ConnectionTrait,
{
    db.query_all_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "PRAGMA foreign_key_check",
    ))
    .await?
    .iter()
    .map(|row| {
        Ok(ForeignKeyViolation {
            table: row.try_get_by_index(0)?,
            rowid: row.try_get_by_index(1)?,
            parent: row.try_get_by_index(2)?,
            foreign_key: row.try_get_by_index(3)?,
        })
    })
    .collect()
}

async fn foreign_keys_enabled(db: &DatabaseConnection) -> Result<bool, ForgeMigrationsError> {
    let row = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "PRAGMA foreign_keys",
        ))
        .await
        .map_err(pragma_error)?
        .ok_or_else(|| pragma_error(DbErr::RecordNotFound("PRAGMA foreign_keys".to_owned())))?;
    Ok(row.try_get_by_index::<i64>(0).map_err(pragma_error)? != 0)
}

async fn set_foreign_keys(
    db: &DatabaseConnection,
    enabled: bool,
) -> Result<(), ForgeMigrationsError> {
    db.execute_unprepared(if enabled {
        "PRAGMA foreign_keys = ON"
    } else {
        "PRAGMA foreign_keys = OFF"
    })
    .await
    .map_err(pragma_error)?;
    let actual = foreign_keys_enabled(db).await?;
    if actual == enabled {
        Ok(())
    } else {
        Err(ForgeMigrationsError::SqliteForeignKeyState {
            requested: enabled,
            actual,
        })
    }
}

fn pragma_error(error: DbErr) -> ForgeMigrationsError {
    ForgeMigrationsError::SqliteForeignKeys(DriverError::new(DriverStage::Operation, error))
}

/// The pool size limit of `db`; `None` when it is not a native `SQLite` pool (`SeaORM`'s mock
/// and proxy connections, or a build without the `sqlite` feature).
#[cfg_attr(
    not(feature = "sqlite"),
    expect(
        unused_variables,
        reason = "a build without SQLite has no native SQLite pool"
    )
)]
fn max_connections(db: &DatabaseConnection) -> Option<u32> {
    #[cfg(feature = "sqlite")]
    if let sea_orm_migration::sea_orm::DatabaseConnectionType::SqlxSqlitePoolConnection(_) =
        &db.inner
    {
        return Some(
            db.get_sqlite_connection_pool()
                .options()
                .get_max_connections(),
        );
    }
    None
}
