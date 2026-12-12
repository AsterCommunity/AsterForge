//! The next id: the account table's key continues after the highest id the legacy table ever
//! handed out (its high-water mark), deleted ones included, so no id of a removed user names a new
//! account.

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::transaction::with_transaction;
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use sea_orm_migration::SchemaManagerConnection;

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
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "`DatabaseBackend` is `#[non_exhaustive]`: SQLite takes the arm a backend sea-orm \
                  adds later takes, which `match_same_arms` keeps from being listed twice"
    )]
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
        DatabaseBackend::MySql => mysql_counter(conn, users).await?,
        _ => {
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
/// the backend allows it, never lowering it: `PostgreSQL` sets its sequence, `SQLite` raises
/// `sqlite_sequence`.
/// `MySQL` moves its counter past copied ids itself; [`raise_mysql_counter`] does the rest after
/// the commit.
pub(super) async fn set_next_id(
    conn: &impl ConnectionTrait,
    next: i64,
) -> Result<(), AccountImportError> {
    let backend = conn.get_database_backend();
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "`DatabaseBackend` is `#[non_exhaustive]`: SQLite takes the arm a backend sea-orm \
                  adds later takes, which `match_same_arms` keeps from being listed twice"
    )]
    match backend {
        DatabaseBackend::MySql => {}
        DatabaseBackend::Postgres => {
            conn.execute_raw(Statement::from_sql_and_values(
                backend,
                // `nextval` is the value the sequence would hand out now; never set it lower.
                format!(
                    "SELECT setval(pg_get_serial_sequence('{table}', '{id}'), \
                     GREATEST($1, nextval(pg_get_serial_sequence('{table}', '{id}'))), false)",
                    table = names::TABLE,
                    id = names::ID
                ),
                [next.into()],
            ))
            .await?;
        }
        _ => {
            // `seq` is the highest id handed out; the copy's inserts created the row unless the
            // legacy table was empty.
            let raised = conn
                .execute_raw(Statement::from_sql_and_values(
                    backend,
                    "UPDATE sqlite_sequence SET seq = MAX(seq, ?) WHERE name = ?",
                    [next.saturating_sub(1).into(), names::TABLE.into()],
                ))
                .await?;
            if raised.rows_affected() == 0 {
                conn.execute_raw(Statement::from_sql_and_values(
                    backend,
                    "INSERT INTO sqlite_sequence (name, seq) VALUES (?, ?)",
                    [names::TABLE.into(), next.saturating_sub(1).into()],
                ))
                .await?;
            }
        }
    }
    Ok(())
}

/// On `MySQL`, raises the account table's `AUTO_INCREMENT` to `next` when it is lower, never
/// lowering it. `ALTER TABLE` commits implicitly, so it runs after the copy committed, on one
/// pinned connection; a rerun of the import sets it again.
pub(super) async fn raise_mysql_counter(
    conn: &SchemaManagerConnection<'_>,
    next: i64,
) -> Result<(), AccountImportError> {
    if conn.get_database_backend() != DatabaseBackend::MySql {
        return Ok(());
    }
    // A transaction only pins the connection: the `ALTER` commits implicitly.
    with_transaction(conn, async |pinned| {
        let current = mysql_counter(pinned, names::TABLE).await?.unwrap_or(1);
        if next > current {
            pinned
                .execute_sql(&format!(
                    "ALTER TABLE `{}` AUTO_INCREMENT = {next}",
                    names::TABLE
                ))
                .await?;
        }
        Ok::<_, AccountImportError>(())
    })
    .await
}

/// `table`'s `AUTO_INCREMENT` on `MySQL`, read with the statistics cache off (it would answer
/// with a stale counter) on `conn`, which must be one connection (a transaction); the session's
/// setting is restored whatever the read did.
async fn mysql_counter(
    conn: &impl ConnectionTrait,
    table: &'static str,
) -> Result<Option<i64>, AccountImportError> {
    let backend = DatabaseBackend::MySql;
    let previous = scalar(
        conn,
        Statement::from_string(
            backend,
            "SELECT CAST(@@SESSION.information_schema_stats_expiry AS SIGNED)",
        ),
    )
    .await?
    .unwrap_or(0);
    conn.execute_sql("SET SESSION information_schema_stats_expiry = 0")
        .await?;
    let counter = scalar(
        conn,
        Statement::from_sql_and_values(
            backend,
            "SELECT CAST(AUTO_INCREMENT AS SIGNED) FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?",
            [table.into()],
        ),
    )
    .await;
    let restored = conn
        .execute_sql(&format!(
            "SET SESSION information_schema_stats_expiry = {previous}"
        ))
        .await;
    let counter = counter?;
    restored?;
    Ok(counter)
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
/// `name` quoted for `backend`, the quote character doubled inside (catalog names can hold it).
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "`DatabaseBackend` is `#[non_exhaustive]`: `PostgreSQL` and `SQLite` take the arm a \
              backend sea-orm adds later takes, which `match_same_arms` keeps from being listed twice"
)]
pub(super) fn quoted(backend: DatabaseBackend, name: &str) -> String {
    match backend {
        DatabaseBackend::MySql => format!("`{}`", name.replace('`', "``")),
        _ => format!("\"{}\"", name.replace('"', "\"\"")),
    }
}
