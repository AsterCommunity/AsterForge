use aster_forge_db::ExecuteSql as _;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_query::{
    Alias, IntoIndexColumn, PostgresQueryBuilder, extension::postgres::Extension,
};

use crate::is_plain_identifier;
use sea_orm_migration::sea_orm::Statement;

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

/// Creates the `SQLite` FTS5 search of each of `configs` (#611): first checks, with one query,
/// that this `SQLite` has FTS5 and its `trigram` tokenizer (built with `ENABLE_FTS5`, version
/// 3.34.0 or later), then creates each virtual table, backfills it from its source table and
/// adds the synchronization triggers, keyed by the source table's `id` column.
///
/// The probe reads `SQLite`'s compile options, so it has two limits: an `SQLite` that has FTS5 as a
/// loadable or statically registered extension, not compiled in with `SQLITE_ENABLE_FTS5`, is
/// refused; and one built with `SQLITE_OMIT_COMPILEOPTION_DIAGS` fails the probe with the
/// driver's "no such function" error, unchanged. The `SQLite` Forge bundles (`libsqlite3-sys`,
/// `bundled`) is built with `SQLITE_ENABLE_FTS5`.
///
/// # Errors
///
/// [`DbErr::Migration`] before any statement runs: when `manager` is not on `SQLite`, or this
/// `SQLite` has no FTS5 or no `trigram` tokenizer (naming what it lacks); an error for a
/// configuration with an invalid identifier or no indexed columns; or the failed statement's
/// driver error, unchanged.
pub async fn create_sqlite_fts(
    manager: &SchemaManager<'_>,
    configs: &[SqliteFtsConfig<'_>],
) -> Result<(), DbErr> {
    let mut statements = Vec::new();
    for config in configs {
        statements.extend(sqlite_fts_up_statements(config)?);
    }
    require_fts5_trigram(manager).await?;
    execute_sqlite_statements(manager, statements).await
}

/// Drops the synchronization triggers and the virtual table of each of `configs`, the reverse of
/// [`create_sqlite_fts`]. Pass the configurations in the reverse of their creation order.
///
/// # Errors
///
/// [`DbErr::Migration`] before any statement runs when `manager` is not on `SQLite`; an error for
/// a configuration with an invalid identifier or no indexed columns; or the failed statement's
/// driver error, unchanged.
pub async fn drop_sqlite_fts(
    manager: &SchemaManager<'_>,
    configs: &[SqliteFtsConfig<'_>],
) -> Result<(), DbErr> {
    let mut statements = Vec::new();
    for config in configs {
        statements.extend(sqlite_fts_down_statements(config)?);
    }
    require_sqlite(manager.get_database_backend())?;
    execute_sqlite_statements(manager, statements).await
}

/// The oldest `SQLite` with FTS5's `trigram` tokenizer.
const SQLITE_TRIGRAM_MINIMUM: (u32, u32, u32) = (3, 34, 0);

/// Refuses an `SQLite` without FTS5 or its `trigram` tokenizer, which [`create_sqlite_fts`]
/// needs: one typed query, so the operator reads what is missing instead of a driver error from
/// the first `CREATE VIRTUAL TABLE`.
async fn require_fts5_trigram(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let backend = manager.get_database_backend();
    require_sqlite(backend)?;
    let db = manager.get_connection();
    let row = db
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT sqlite_compileoption_used('ENABLE_FTS5'), sqlite_version()",
        ))
        .await?
        .ok_or_else(|| DbErr::Migration("the SQLite FTS5 probe returned no row".to_owned()))?;
    let fts5: i64 = row.try_get_by_index(0)?;
    let version: String = row.try_get_by_index(1)?;
    let fts5 = if fts5 == 0 {
        Fts5::Missing
    } else {
        Fts5::Compiled
    };
    fts5_refusal(fts5, &version).map_or(Ok(()), |refusal| Err(DbErr::Migration(refusal)))
}

/// Refuses another backend by type, before the probe or any statement: the probe's functions and
/// the FTS5 statements are `SQLite`'s (on `MySQL`, the drop statements would run and drop
/// same-named objects).
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "`DatabaseBackend` is `#[non_exhaustive]`: every backend but SQLite is refused, as one sea-orm adds later is"
)]
fn require_sqlite(backend: sea_orm_migration::sea_orm::DatabaseBackend) -> Result<(), DbErr> {
    match backend {
        sea_orm_migration::sea_orm::DatabaseBackend::Sqlite => Ok(()),
        other => Err(DbErr::Migration(format!(
            "SQLite search (FTS5) needs an SQLite connection, and this one is {other:?}"
        ))),
    }
}

/// Whether `SQLite` was built with FTS5 (`sqlite_compileoption_used('ENABLE_FTS5')`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fts5 {
    Compiled,
    Missing,
}

/// What a `SQLite` with FTS5 compiled in or not, at `version`, lacks for [`create_sqlite_fts`],
/// or `None` when it has everything.
fn fts5_refusal(fts5: Fts5, version: &str) -> Option<String> {
    let mut numbers = version.split('.').map(|part| part.parse::<u32>().ok());
    let parsed = match (numbers.next(), numbers.next(), numbers.next()) {
        (Some(Some(major)), Some(Some(minor)), patch) => {
            Some((major, minor, patch.flatten().unwrap_or(0)))
        }
        _ => None,
    };
    let trigram = parsed.is_some_and(|parsed| parsed >= SQLITE_TRIGRAM_MINIMUM);
    match (fts5 == Fts5::Compiled, trigram) {
        (true, true) => None,
        (false, _) => Some(format!(
            "SQLite search needs FTS5, and this SQLite ({version}) was built without it \
             (ENABLE_FTS5): use an SQLite build with FTS5"
        )),
        (true, false) if parsed.is_none() => Some(format!(
            "SQLite search needs FTS5's trigram tokenizer, which needs SQLite 3.34.0 or later, \
             and this SQLite's version ({version}) could not be read"
        )),
        (true, false) => Some(format!(
            "SQLite search needs FTS5's trigram tokenizer, which needs SQLite 3.34.0 or later, \
             and this SQLite is {version}: upgrade SQLite"
        )),
    }
}

/// Builds the `SQLite` FTS5 table, backfill, and synchronization trigger statements, keyed by the
/// source table's `id` column.
///
/// The emitted SQL is frozen: shipped product migrations replay it on fresh databases, so it
/// never changes (its update trigger fires on the indexed columns only; ids are not updated).
///
/// # Errors
///
/// Returns an error when the configuration contains an invalid identifier or no indexed columns.
pub(crate) fn sqlite_fts_up_statements(config: &SqliteFtsConfig<'_>) -> Result<Vec<String>, DbErr> {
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

/// Builds the `SQLite` statements that remove FTS synchronization and the virtual table.
///
/// # Errors
///
/// Returns an error when the configuration contains an invalid identifier or no indexed columns.
pub(crate) fn sqlite_fts_down_statements(
    config: &SqliteFtsConfig<'_>,
) -> Result<Vec<String>, DbErr> {
    validate_sqlite_fts_config(config)?;
    Ok(vec![
        format!("DROP TRIGGER IF EXISTS {}", config.insert_trigger),
        format!("DROP TRIGGER IF EXISTS {}", config.delete_trigger),
        format!("DROP TRIGGER IF EXISTS {}", config.update_trigger),
        format!("DROP TABLE IF EXISTS {}", config.virtual_table),
    ])
}

/// Executes generated `SQLite` migration statements in order; a failure is the driver's error,
/// unchanged, with its classification (#611).
async fn execute_sqlite_statements(
    manager: &SchemaManager<'_>,
    statements: Vec<String>,
) -> Result<(), DbErr> {
    let db = manager.get_connection();
    for sql in statements {
        db.execute_sql(&sql).await?;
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
        validate_identifier(identifier)?;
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

/// A name written unquoted into search SQL: a plain identifier ([`is_plain_identifier`]), so it
/// never reads as a number (an all-digit `SQLite` column would be a literal in the backfill).
fn validate_identifier(identifier: &str) -> Result<(), DbErr> {
    if is_plain_identifier(identifier) {
        return Ok(());
    }
    Err(DbErr::Custom(format!(
        "invalid migration search identifier: {identifier:?}"
    )))
}

#[cfg(test)]
mod tests;
