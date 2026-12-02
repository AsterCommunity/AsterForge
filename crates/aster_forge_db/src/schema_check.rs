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
