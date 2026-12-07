//! What the catalog must confirm about a table before anything reads or changes it: the table
//! and its columns exist, the key identifies one row, and how many characters each column holds.

use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use sea_orm_migration::prelude::SchemaManager;

use super::{CanonicalColumnsError, CanonicalTable, TableShape};

/// Checks `table` against the catalog and returns its shape.
pub(super) async fn inspect(
    manager: &SchemaManager<'_>,
    table: &CanonicalTable,
) -> Result<TableShape, CanonicalColumnsError> {
    if !manager.has_table(table.name).await? {
        return Err(CanonicalColumnsError::TableMissing { table: table.name });
    }
    for column in std::iter::once(table.key).chain(table.column_names()) {
        if !manager.has_column(table.name, column).await? {
            return Err(CanonicalColumnsError::ColumnMissing {
                table: table.name,
                column,
            });
        }
    }
    let db = manager.get_connection();
    let backend = manager.get_database_backend();
    if !key_is_unique(db, backend, table.name, table.key).await? {
        return Err(CanonicalColumnsError::KeyNotUnique {
            table: table.name,
            key: table.key,
        });
    }
    let capacities = capacities(db, backend, table).await?;
    Ok(TableShape { capacities })
}

/// Whether `key` alone is the primary key of `table` or the only column of a unique index that
/// covers every row (no partial or expression index).
async fn key_is_unique<C: ConnectionTrait>(
    db: &C,
    backend: DatabaseBackend,
    table: &str,
    key: &str,
) -> Result<bool, CanonicalColumnsError> {
    let sql = match backend {
        DatabaseBackend::Postgres => {
            "SELECT CAST(COUNT(*) AS BIGINT) FROM pg_index i \
             JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = i.indkey[0] \
             WHERE i.indrelid = to_regclass($1::text) AND i.indisunique AND i.indnkeyatts = 1 \
             AND i.indpred IS NULL AND i.indexprs IS NULL AND a.attname::text = $2"
        }
        DatabaseBackend::MySql => {
            "SELECT CAST(COUNT(*) AS SIGNED) FROM (SELECT INDEX_NAME \
             FROM information_schema.STATISTICS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? AND NON_UNIQUE = 0 \
             GROUP BY INDEX_NAME HAVING COUNT(*) = 1 AND MAX(COLUMN_NAME) = ?) AS unique_keys"
        }
        // The rowid alias or a one-column primary key, or a one-column, non-partial unique index.
        _ => {
            "SELECT \
             COALESCE((SELECT CAST(COUNT(*) = 1 AND SUM(name = ?2 COLLATE NOCASE) = 1 AS INTEGER) \
              FROM pragma_table_info(?1) WHERE pk > 0), 0) \
             + (SELECT COUNT(*) FROM pragma_index_list(?1) AS l \
                WHERE l.\"unique\" = 1 AND l.partial = 0 \
                AND (SELECT COUNT(*) FROM pragma_index_xinfo(l.name) WHERE key = 1) = 1 \
                AND (SELECT name FROM pragma_index_xinfo(l.name) WHERE key = 1) = ?2 \
                COLLATE NOCASE)"
        }
    };
    let found = db
        .query_one_raw(Statement::from_sql_and_values(
            backend,
            sql,
            [table.into(), key.into()],
        ))
        .await?
        .map(|row| row.try_get_by_index::<Option<i64>>(0))
        .transpose()?
        .flatten()
        .unwrap_or(0);
    Ok(found > 0)
}

/// The most characters each configured column holds, in configuration order: the declared
/// `varchar` length on `PostgreSQL` and `MySQL` (`None` for unbounded types), `None` on `SQLite`,
/// which does not enforce it.
async fn capacities<C: ConnectionTrait>(
    db: &C,
    backend: DatabaseBackend,
    table: &CanonicalTable,
) -> Result<Vec<Option<u32>>, CanonicalColumnsError> {
    let sql = match backend {
        DatabaseBackend::Postgres => {
            "SELECT column_name::text, CAST(character_maximum_length AS BIGINT) \
             FROM information_schema.columns \
             WHERE table_schema = current_schema() AND table_name = $1"
        }
        DatabaseBackend::MySql => {
            "SELECT COLUMN_NAME, CAST(CHARACTER_MAXIMUM_LENGTH AS SIGNED) \
             FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?"
        }
        _ => return Ok(vec![None; table.columns.len()]),
    };
    let rows = db
        .query_all_raw(Statement::from_sql_and_values(
            backend,
            sql,
            [table.name.into()],
        ))
        .await?;
    let mut present = Vec::with_capacity(rows.len());
    for row in &rows {
        present.push((
            row.try_get_by_index::<String>(0)?,
            row.try_get_by_index::<Option<i64>>(1)?,
        ));
    }
    // PostgreSQL resolves quoted names exactly, MySQL without case.
    let exact = backend == DatabaseBackend::Postgres;
    Ok(table
        .column_names()
        .map(|column| {
            present
                .iter()
                .find(|(name, _)| {
                    if exact {
                        name == column
                    } else {
                        name.eq_ignore_ascii_case(column)
                    }
                })
                .and_then(|(_, length)| *length)
                .and_then(|length| u32::try_from(length).ok())
        })
        .collect())
}
