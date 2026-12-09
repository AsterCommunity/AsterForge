//! The next id: the account table's key continues after the highest id the legacy table ever
//! handed out (its high-water mark), deleted ones included, so no id of a removed user names a new
//! account.

use aster_forge_db::ExecuteSql as _;
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

use super::error::AccountImportError;
use crate::accounts::migrations::names;

/// The first id the legacy table has not handed out: past its highest row and past its counter
/// (the `PostgreSQL` sequence, the `MySQL` `AUTO_INCREMENT`, `SQLite`'s `sqlite_sequence` for an
/// `AUTOINCREMENT` table). At least 1.
pub(super) async fn legacy_next_id(
    conn: &impl ConnectionTrait,
    users: &'static str,
) -> Result<i64, AccountImportError> {
    let backend = conn.get_database_backend();
    let past_rows = scalar(
        conn,
        Statement::from_string(
            backend,
            format!(
                "SELECT COALESCE(MAX(id), 0) + 1 FROM {}",
                quoted(backend, users)
            ),
        ),
    )
    .await?
    .unwrap_or(1);
    let counter = match backend {
        DatabaseBackend::Postgres => {
            // `pg_sequence_last_value` is NULL before the first `nextval`.
            scalar(
                conn,
                Statement::from_sql_and_values(
                    backend,
                    "SELECT pg_sequence_last_value(pg_get_serial_sequence($1, 'id')::regclass) + 1",
                    [users.into()],
                ),
            )
            .await?
        }
        DatabaseBackend::MySql => {
            // The statistics cache would answer with a stale counter.
            conn.execute_sql("SET SESSION information_schema_stats_expiry = 0")
                .await?;
            scalar(
                conn,
                Statement::from_sql_and_values(
                    backend,
                    "SELECT CAST(AUTO_INCREMENT AS SIGNED) FROM information_schema.TABLES \
                     WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?",
                    [users.into()],
                ),
            )
            .await?
        }
        DatabaseBackend::Sqlite => {
            let has_sequence = scalar(
                conn,
                Statement::from_string(
                    backend,
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' \
                     AND name = 'sqlite_sequence'",
                ),
            )
            .await?
            .unwrap_or(0)
                > 0;
            if has_sequence {
                scalar(
                    conn,
                    Statement::from_sql_and_values(
                        backend,
                        "SELECT seq + 1 FROM sqlite_sequence WHERE name = ?",
                        [users.into()],
                    ),
                )
                .await?
            } else {
                None
            }
        }
    };
    Ok(past_rows.max(counter.unwrap_or(1)).max(1))
}

/// Moves the account table's counter to hand out `next` next, inside the copy's transaction where
/// the backend allows it: `PostgreSQL` sets its sequence, `SQLite` raises `sqlite_sequence`.
/// `MySQL` moves its counter past copied ids itself; [`raise_mysql_counter`] does the rest after
/// the commit.
pub(super) async fn set_next_id(
    conn: &impl ConnectionTrait,
    next: i64,
) -> Result<(), AccountImportError> {
    let backend = conn.get_database_backend();
    match backend {
        DatabaseBackend::Postgres => {
            conn.execute_raw(Statement::from_sql_and_values(
                backend,
                format!(
                    "SELECT setval(pg_get_serial_sequence('{}', '{}'), $1, false)",
                    names::TABLE,
                    names::ID
                ),
                [next.into()],
            ))
            .await?;
        }
        DatabaseBackend::Sqlite => {
            // `seq` is the highest id handed out; the copy's inserts created the row unless the
            // legacy table was empty.
            let raised = conn
                .execute_raw(Statement::from_sql_and_values(
                    backend,
                    "UPDATE sqlite_sequence SET seq = MAX(seq, ?) WHERE name = ?",
                    [(next - 1).into(), names::TABLE.into()],
                ))
                .await?;
            if raised.rows_affected() == 0 {
                conn.execute_raw(Statement::from_sql_and_values(
                    backend,
                    "INSERT INTO sqlite_sequence (name, seq) VALUES (?, ?)",
                    [names::TABLE.into(), (next - 1).into()],
                ))
                .await?;
            }
        }
        DatabaseBackend::MySql => {}
    }
    Ok(())
}

/// On `MySQL`, raises the account table's `AUTO_INCREMENT` to `next` when it is lower. `ALTER
/// TABLE` commits implicitly, so it runs after the copy committed; the counter only moves up, and
/// a rerun of the import sets it again.
pub(super) async fn raise_mysql_counter(
    conn: &impl ConnectionTrait,
    next: i64,
) -> Result<(), AccountImportError> {
    if conn.get_database_backend() != DatabaseBackend::MySql {
        return Ok(());
    }
    conn.execute_sql(&format!(
        "ALTER TABLE `{}` AUTO_INCREMENT = {next}",
        names::TABLE
    ))
    .await?;
    Ok(())
}

/// The first column of the first row, as an integer.
async fn scalar(
    conn: &impl ConnectionTrait,
    statement: Statement,
) -> Result<Option<i64>, AccountImportError> {
    Ok(match conn.query_one_raw(statement).await? {
        Some(row) => row.try_get_by_index::<Option<i64>>(0)?,
        None => None,
    })
}

/// `name` quoted for `backend`; names are checked plain identifiers.
fn quoted(backend: DatabaseBackend, name: &str) -> String {
    match backend {
        DatabaseBackend::MySql => format!("`{name}`"),
        _ => format!("\"{name}\""),
    }
}
