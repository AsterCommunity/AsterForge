//! Which tables already reference accounts: once one holds a row, the account table is the truth
//! and the import must not copy the legacy table over it.

use std::collections::BTreeSet;

use aster_forge_db_migration::PreflightConnection;
use sea_orm::{DatabaseBackend, DbErr, Statement};

use super::sequence::quoted;
use crate::ACCOUNTS_TABLE;

/// Every table with a row whose foreign key names an account, by name, sorted.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "`DatabaseBackend` is `#[non_exhaustive]`: SQLite takes the arm a backend sea-orm adds \
              later takes, which `match_same_arms` keeps from being listed twice"
)]
pub(super) async fn referencing(db: &PreflightConnection<'_>) -> Result<Vec<String>, DbErr> {
    let backend = db.backend();
    let keys = match backend {
        // `regclass` prints the name as it must be written (quoted, qualified when needed).
        DatabaseBackend::Postgres => Statement::from_sql_and_values(
            backend,
            "SELECT c.conrelid::regclass::text, quote_ident(a.attname) \
             FROM pg_constraint c \
             JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = ANY (c.conkey) \
             WHERE c.contype = 'f' AND c.confrelid = to_regclass($1)",
            [ACCOUNTS_TABLE.into()],
        ),
        DatabaseBackend::MySql => Statement::from_sql_and_values(
            backend,
            "SELECT TABLE_NAME, COLUMN_NAME FROM information_schema.KEY_COLUMN_USAGE \
             WHERE TABLE_SCHEMA = DATABASE() AND REFERENCED_TABLE_SCHEMA = DATABASE() \
             AND REFERENCED_TABLE_NAME = ?",
            [ACCOUNTS_TABLE.into()],
        ),
        _ => Statement::from_sql_and_values(
            backend,
            "SELECT m.name, f.\"from\" FROM sqlite_master m, pragma_foreign_key_list(m.name) f \
             WHERE m.type = 'table' AND f.\"table\" = ? COLLATE NOCASE",
            [ACCOUNTS_TABLE.into()],
        ),
    };
    let mut tables = BTreeSet::new();
    for row in db.query_all(keys).await? {
        let table: String = row.try_get_by_index(0)?;
        let column: String = row.try_get_by_index(1)?;
        let (table_sql, column_sql) = match backend {
            DatabaseBackend::Postgres => (table.clone(), column),
            _ => (quoted(backend, &table), quoted(backend, &column)),
        };
        let used = db
            .query_one(Statement::from_string(
                backend,
                format!("SELECT 1 FROM {table_sql} WHERE {column_sql} IS NOT NULL LIMIT 1"),
            ))
            .await?
            .is_some();
        if used {
            tables.insert(table);
        }
    }
    Ok(tables.into_iter().collect())
}
