//! The `SQLite`-safe migration run.
//!
//! A product migration that rebuilds a table on `SQLite` (create the new table, copy, drop the
//! old one, rename) must run with foreign keys off, or dropping a parent table deletes or
//! detaches its children. `SQLite` ignores `PRAGMA foreign_keys` inside a transaction, so the
//! run turns them off on the connection before the migration lock's `BEGIN IMMEDIATE`, checks
//! `PRAGMA foreign_key_check` before the commit (rolling back on any violation), and restores the
//! connection's own setting on every path. The pragma is per connection: the writer pool must
//! hold exactly one, or the migration could run on a connection that still enforces them.

use aster_forge_db::{DriverError, DriverStage, ExecuteSql as _};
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

/// `SQLite`'s per-connection foreign-key setting (`PRAGMA foreign_keys`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForeignKeyEnforcement {
    /// Foreign keys are enforced.
    On,
    /// Foreign keys are not enforced.
    Off,
}

impl ForeignKeyEnforcement {
    /// The other setting.
    #[must_use]
    pub const fn other(self) -> Self {
        match self {
            Self::On => Self::Off,
            Self::Off => Self::On,
        }
    }

    const fn pragma(self) -> &'static str {
        match self {
            Self::On => "PRAGMA foreign_keys = ON",
            Self::Off => "PRAGMA foreign_keys = OFF",
        }
    }
}

impl std::fmt::Display for ForeignKeyEnforcement {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::On => "on",
            Self::Off => "off",
        })
    }
}

/// Foreign keys turned off on `db`'s one connection for the run, with the setting to restore.
/// [`Self::restore`] ends it; the run sits between the two, so no future wraps another.
#[must_use = "restore the foreign-key setting after the run"]
pub(super) struct ForeignKeysOff {
    restore: ForeignKeyEnforcement,
}

impl ForeignKeysOff {
    /// Turns foreign keys off on `db`, after refusing, before touching the connection, a pool
    /// that may hold more than one connection.
    pub(super) async fn begin(db: &DatabaseConnection) -> Result<Self, ForgeMigrationsError> {
        let max_connections = max_connections(db);
        if max_connections != Some(1) {
            return Err(ForgeMigrationsError::SqliteWriterPool { max_connections });
        }
        let restore = foreign_keys(db).await?;
        if let Err(error) = set_foreign_keys(db, ForeignKeyEnforcement::Off).await {
            // The run fails with the configuration error; restoring is best effort.
            if let Err(failed) = set_foreign_keys(db, restore).await {
                log_restore_failure(&failed);
            }
            return Err(error);
        }
        Ok(Self { restore })
    }

    /// Restores the setting whatever `result` is; the run's own error wins over a failed
    /// restore, which is logged.
    pub(super) async fn restore<T>(
        self,
        db: &DatabaseConnection,
        result: Result<T, ForgeMigrationsError>,
    ) -> Result<T, ForgeMigrationsError> {
        match (result, set_foreign_keys(db, self.restore).await) {
            (Ok(value), Ok(())) => Ok(value),
            (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
            (Err(error), Err(restore)) => {
                log_restore_failure(&restore);
                Err(error)
            }
        }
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

async fn foreign_keys<C: ConnectionTrait>(
    db: &C,
) -> Result<ForeignKeyEnforcement, ForgeMigrationsError> {
    let row = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "PRAGMA foreign_keys",
        ))
        .await
        .map_err(pragma_error)?
        .ok_or_else(|| pragma_error(DbErr::RecordNotFound("PRAGMA foreign_keys".to_owned())))?;
    Ok(
        if row.try_get_by_index::<i64>(0).map_err(pragma_error)? == 0 {
            ForeignKeyEnforcement::Off
        } else {
            ForeignKeyEnforcement::On
        },
    )
}

/// Refuses to migrate on a connection that enforces foreign keys. A pool of one connection
/// still replaces it when it expires or breaks, so the migration transaction may hold a new
/// connection, not the one [`ForeignKeysOff::begin`] turned them off on; `SQLite` cannot turn them
/// off inside the transaction, so the run stops before any change instead.
pub(super) async fn ensure_off<C: ConnectionTrait>(db: &C) -> Result<(), ForgeMigrationsError> {
    match foreign_keys(db).await? {
        ForeignKeyEnforcement::On => Err(ForgeMigrationsError::SqliteForeignKeyState {
            requested: ForeignKeyEnforcement::Off,
        }),
        ForeignKeyEnforcement::Off => Ok(()),
    }
}

async fn set_foreign_keys(
    db: &DatabaseConnection,
    requested: ForeignKeyEnforcement,
) -> Result<(), ForgeMigrationsError> {
    db.execute_sql(requested.pragma())
        .await
        .map_err(pragma_error)?;
    if foreign_keys(db).await? == requested {
        Ok(())
    } else {
        Err(ForgeMigrationsError::SqliteForeignKeyState { requested })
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

// The unit tests open a SQLite database.
#[cfg(all(test, feature = "sqlite"))]
mod tests;
