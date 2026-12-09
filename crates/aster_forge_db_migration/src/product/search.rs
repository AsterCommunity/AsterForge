use aster_forge_db::ExecuteSql as _;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_query::{
    Alias, IntoIndexColumn, PostgresQueryBuilder, extension::postgres::Extension,
};

/// `SQLite` FTS5 virtual table and synchronization-trigger names used by one migration.
pub struct SqliteFtsConfig<'a> {
    /// Name of the `SQLite` FTS5 virtual table to create.
    pub virtual_table: &'a str,
    /// Content table whose rows the FTS index mirrors.
    pub source_table: &'a str,
    /// Source columns mirrored into the virtual table.
    pub columns: &'a [&'a str],
    /// Name of the insert-synchronization trigger.
    pub insert_trigger: &'a str,
    /// Name of the delete-synchronization trigger.
    pub delete_trigger: &'a str,
    /// Name of the update-synchronization trigger.
    pub update_trigger: &'a str,
}

/// Builds the `SQLite` FTS5 table, backfill, and synchronization trigger statements, keyed by the
/// source table's `id` column.
///
/// The emitted SQL is frozen: shipped product migrations replay it on fresh databases, so it
/// never changes (its update trigger fires on the indexed columns only; ids are not updated).
/// Tables keyed by another integer column, or whose key can change, use
/// [`sqlite_fts_up_statements_with_rowid`].
///
/// # Errors
///
/// Returns an error when the configuration contains an invalid identifier or no indexed columns.
pub fn sqlite_fts_up_statements(config: &SqliteFtsConfig<'_>) -> Result<Vec<String>, DbErr> {
    validate_sqlite_fts_config(config)?;
    let column_list = config.columns.join(", ");
    let new_values = config
        .columns
        .iter()
        .map(|column| format!("new.{column}"))
        .collect::<Vec<_>>()
        .join(", ");
    let update_assignments = config
        .columns
        .iter()
        .map(|column| format!("{column} = new.{column}"))
        .collect::<Vec<_>>()
        .join(", ");

    Ok(vec![
        format!(
            "CREATE VIRTUAL TABLE IF NOT EXISTS {} USING fts5({}, tokenize='trigram')",
            config.virtual_table, column_list
        ),
        format!("DELETE FROM {}", config.virtual_table),
        format!(
            "INSERT INTO {}(rowid, {}) SELECT id, {} FROM {}",
            config.virtual_table, column_list, column_list, config.source_table
        ),
        format!(
            "CREATE TRIGGER IF NOT EXISTS {} AFTER INSERT ON {} BEGIN \
             INSERT INTO {}(rowid, {}) VALUES (new.id, {}); END",
            config.insert_trigger,
            config.source_table,
            config.virtual_table,
            column_list,
            new_values,
        ),
        format!(
            "CREATE TRIGGER IF NOT EXISTS {} AFTER DELETE ON {} BEGIN \
             DELETE FROM {} WHERE rowid = old.id; END",
            config.delete_trigger, config.source_table, config.virtual_table
        ),
        format!(
            "CREATE TRIGGER IF NOT EXISTS {} AFTER UPDATE OF {} ON {} BEGIN \
             UPDATE {} SET {} WHERE rowid = new.id; END",
            config.update_trigger,
            column_list,
            config.source_table,
            config.virtual_table,
            update_assignments,
        ),
    ])
}

/// Builds the `SQLite` FTS5 table, backfill, and synchronization trigger statements, keyed by
/// `rowid_column`.
///
/// `rowid_column` is the integer key of `source_table` that becomes the FTS `rowid` in the
/// backfill and all three triggers, for example `user_id` on a table keyed by it. Query with the
/// same column through `aster_forge_db::search_query::sqlite_fts_match_condition`. The down
/// statements do not depend on it.
///
/// # Errors
///
/// Returns an error when the configuration or `rowid_column` contains an invalid identifier, or
/// when there are no indexed columns.
pub fn sqlite_fts_up_statements_with_rowid(
    config: &SqliteFtsConfig<'_>,
    rowid_column: &str,
) -> Result<Vec<String>, DbErr> {
    validate_sqlite_fts_config(config)?;
    validate_sqlite_identifier(rowid_column)?;
    let column_list = config.columns.join(", ");
    let new_values = config
        .columns
        .iter()
        .map(|column| format!("new.{column}"))
        .collect::<Vec<_>>()
        .join(", ");
    // The update trigger fires on any row update whose key or indexed text changed, including a
    // key changed through the `rowid` alias (`UPDATE t SET rowid = …`, which `UPDATE OF key`
    // misses), and re-keys the row: delete it under the old key, insert it under the new one.
    let changed = std::iter::once(rowid_column)
        .chain(
            config
                .columns
                .iter()
                .copied()
                .filter(|column| *column != rowid_column),
        )
        .map(|column| format!("old.{column} IS NOT new.{column}"))
        .collect::<Vec<_>>()
        .join(" OR ");

    Ok(vec![
        format!(
            "CREATE VIRTUAL TABLE IF NOT EXISTS {} USING fts5({}, tokenize='trigram')",
            config.virtual_table, column_list
        ),
        format!("DELETE FROM {}", config.virtual_table),
        format!(
            "INSERT INTO {}(rowid, {}) SELECT {}, {} FROM {}",
            config.virtual_table, column_list, rowid_column, column_list, config.source_table
        ),
        format!(
            "CREATE TRIGGER IF NOT EXISTS {} AFTER INSERT ON {} BEGIN \
             INSERT INTO {}(rowid, {}) VALUES (new.{}, {}); END",
            config.insert_trigger,
            config.source_table,
            config.virtual_table,
            column_list,
            rowid_column,
            new_values,
        ),
        format!(
            "CREATE TRIGGER IF NOT EXISTS {} AFTER DELETE ON {} BEGIN \
             DELETE FROM {} WHERE rowid = old.{}; END",
            config.delete_trigger, config.source_table, config.virtual_table, rowid_column
        ),
        format!(
            "CREATE TRIGGER IF NOT EXISTS {} AFTER UPDATE ON {} WHEN {} BEGIN \
             DELETE FROM {} WHERE rowid = old.{}; \
             INSERT INTO {}(rowid, {}) VALUES (new.{}, {}); END",
            config.update_trigger,
            config.source_table,
            changed,
            config.virtual_table,
            rowid_column,
            config.virtual_table,
            column_list,
            rowid_column,
            new_values,
        ),
    ])
}

/// Builds the `SQLite` statements that remove FTS synchronization and the virtual table.
///
/// # Errors
///
/// Returns an error when the configuration contains an invalid identifier or no indexed columns.
pub fn sqlite_fts_down_statements(config: &SqliteFtsConfig<'_>) -> Result<Vec<String>, DbErr> {
    validate_sqlite_fts_config(config)?;
    Ok(vec![
        format!("DROP TRIGGER IF EXISTS {}", config.insert_trigger),
        format!("DROP TRIGGER IF EXISTS {}", config.delete_trigger),
        format!("DROP TRIGGER IF EXISTS {}", config.update_trigger),
        format!("DROP TABLE IF EXISTS {}", config.virtual_table),
    ])
}

/// Executes generated `SQLite` migration statements in order with caller-provided error context.
///
/// # Errors
///
/// Returns an error containing `error_context` when any generated SQL statement fails.
pub async fn execute_sqlite_statements(
    manager: &SchemaManager<'_>,
    statements: impl IntoIterator<Item = String>,
    error_context: &str,
) -> Result<(), DbErr> {
    let db = manager.get_connection();
    for sql in statements {
        db.execute_sql(&sql)
            .await
            .map_err(|error| DbErr::Custom(format!("{error_context}: {error}")))?;
    }
    Ok(())
}

/// Creates a `PostgreSQL` extension when it is not already installed.
///
/// # Errors
///
/// Returns an error when the generated extension statement fails.
pub async fn ensure_postgres_extension(
    manager: &SchemaManager<'_>,
    extension_name: &str,
) -> Result<(), DbErr> {
    let sql = Extension::create()
        .name(format!("\"{}\"", extension_name.replace('"', "\"\"")))
        .if_not_exists()
        .to_string(PostgresQueryBuilder);
    manager.get_connection().execute_sql(&sql).await?;
    Ok(())
}

/// Builds a `PostgreSQL` GIN trigram index statement.
#[must_use]
pub fn postgres_trigram_index(
    index_name: &str,
    table_name: &str,
    column_name: &str,
) -> IndexCreateStatement {
    Index::create()
        .if_not_exists()
        .name(index_name.replace('"', "\"\""))
        .table(Alias::new(table_name))
        .full_text()
        .col(
            Alias::new(column_name)
                .into_index_column()
                .with_operator_class("gin_trgm_ops"),
        )
        .to_owned()
}

/// Builds a portable `DROP INDEX IF EXISTS` statement for `PostgreSQL` migrations.
#[must_use]
pub fn postgres_drop_index(index_name: &str) -> IndexDropStatement {
    Index::drop()
        .if_exists()
        .name(index_name.replace('"', "\"\""))
        .to_owned()
}

/// Builds `MySQL`'s ngram-backed full-text index statement.
///
/// # Errors
///
/// Returns an error when the index, table, or column identifiers are invalid, or when `columns` is
/// empty.
pub fn mysql_fulltext_index_sql(
    index_name: &str,
    table_name: &str,
    columns: &[&str],
) -> Result<String, DbErr> {
    validate_identifier(index_name)?;
    validate_identifier(table_name)?;
    validate_columns(columns)?;
    Ok(format!(
        "CREATE FULLTEXT INDEX {index_name} ON {table_name} ({}) WITH PARSER ngram",
        columns.join(", ")
    ))
}

fn validate_sqlite_fts_config(config: &SqliteFtsConfig<'_>) -> Result<(), DbErr> {
    for identifier in [
        config.virtual_table,
        config.source_table,
        config.insert_trigger,
        config.delete_trigger,
        config.update_trigger,
    ]
    .into_iter()
    .chain(config.columns.iter().copied())
    {
        validate_sqlite_identifier(identifier)?;
    }
    validate_columns(config.columns)
}

fn validate_columns(columns: &[&str]) -> Result<(), DbErr> {
    if columns.is_empty() {
        return Err(DbErr::Custom(
            "migration search column list must not be empty".to_string(),
        ));
    }
    for column in columns {
        validate_identifier(column)?;
    }
    Ok(())
}

/// Unquoted identifiers: ASCII letters, digits and `_`, not all digits (an unquoted all-digit
/// name is a number). `MySQL` accepts a leading digit otherwise.
fn validate_identifier(identifier: &str) -> Result<(), DbErr> {
    if !identifier.is_empty()
        && identifier
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        && !identifier.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Ok(());
    }
    Err(DbErr::Custom(format!(
        "invalid migration search identifier: {identifier:?}"
    )))
}

/// `SQLite` FTS identifiers are rendered unquoted, so they also must not start with a digit: an
/// all-digit column would read as a numeric literal (`SELECT 123` in the backfill).
fn validate_sqlite_identifier(identifier: &str) -> Result<(), DbErr> {
    validate_identifier(identifier)?;
    if identifier.as_bytes()[0].is_ascii_digit() {
        return Err(DbErr::Custom(format!(
            "invalid migration search identifier: {identifier:?}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
