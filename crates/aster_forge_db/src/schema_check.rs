//! Catalog checks for stores that verify the Forge schema they need.

use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

use crate::DbError;

/// The columns of `table` the store needs that the database lacks: all of
/// them when the table is missing. One catalog query per table, portable
/// across `SQLite`, `PostgreSQL` (the connection's `search_path`) and `MySQL`
/// (the current database).
pub(crate) async fn missing_columns<C: ConnectionTrait>(
    db: &C,
    table: &str,
    required: &[&'static str],
) -> Result<Vec<&'static str>, DbError> {
    let backend = db.get_database_backend();
    let (sql, values): (&str, Vec<sea_orm::Value>) = match backend {
        DatabaseBackend::Postgres => (
            "SELECT attname::text AS name FROM pg_attribute \
             WHERE attrelid = to_regclass($1::text) AND attnum > 0 AND NOT attisdropped",
            vec![table.into()],
        ),
        DatabaseBackend::MySql => (
            "SELECT CAST(column_name AS CHAR) AS name FROM information_schema.columns \
             WHERE table_schema = DATABASE() AND table_name = ?",
            vec![table.into()],
        ),
        _ => ("SELECT name FROM pragma_table_info(?)", vec![table.into()]),
    };
    let present: Vec<String> = db
        .query_all_raw(Statement::from_sql_and_values(backend, sql, values))
        .await?
        .iter()
        .map(|row| row.try_get::<String>("", "name"))
        .collect::<Result<_, _>>()?;
    Ok(required
        .iter()
        .copied()
        .filter(|column| {
            !present.iter().any(|name| {
                // PostgreSQL folds only unquoted names: a quoted "Binding" is
                // not `binding`. MySQL and SQLite compare column names
                // case-insensitively.
                if backend == DatabaseBackend::Postgres {
                    name == column
                } else {
                    name.eq_ignore_ascii_case(column)
                }
            })
        })
        .collect())
}

/// Whether the primary key of `table` is exactly `columns` (in any order):
/// the stores' upserts and fences rely on it (`ON CONFLICT` targets must
/// match a unique key on `PostgreSQL`; without it `MySQL` would keep
/// duplicates).
pub(crate) async fn has_primary_key<C: ConnectionTrait>(
    db: &C,
    table: &str,
    columns: &[&str],
) -> Result<bool, DbError> {
    let backend = db.get_database_backend();
    let sql = match backend {
        DatabaseBackend::Postgres => {
            "SELECT a.attname::text AS name FROM pg_index i \
             JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey) \
             WHERE i.indrelid = to_regclass($1::text) AND i.indisprimary"
        }
        DatabaseBackend::MySql => {
            "SELECT CAST(column_name AS CHAR) AS name FROM information_schema.key_column_usage \
             WHERE table_schema = DATABASE() AND table_name = ? AND constraint_name = 'PRIMARY'"
        }
        _ => "SELECT name FROM pragma_table_info(?) WHERE pk > 0",
    };
    let mut present: Vec<String> = db
        .query_all_raw(Statement::from_sql_and_values(
            backend,
            sql,
            vec![table.into()],
        ))
        .await?
        .iter()
        .map(|row| row.try_get::<String>("", "name"))
        .collect::<Result<_, _>>()?;
    let mut expected: Vec<String> = columns.iter().map(|column| (*column).to_string()).collect();
    if backend != DatabaseBackend::Postgres {
        for name in present.iter_mut().chain(expected.iter_mut()) {
            name.make_ascii_lowercase();
        }
    }
    present.sort();
    expected.sort();
    Ok(present == expected)
}
