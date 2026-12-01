use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::ConnectionTrait;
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
/// Tables keyed by another integer column use [`sqlite_fts_up_statements_with_rowid`].
///
/// # Errors
///
/// Returns an error when the configuration contains an invalid identifier or no indexed columns.
pub fn sqlite_fts_up_statements(config: &SqliteFtsConfig<'_>) -> Result<Vec<String>, DbErr> {
    sqlite_fts_up_statements_with_rowid(config, "id")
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
    validate_identifier(rowid_column)?;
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
            "CREATE TRIGGER IF NOT EXISTS {} AFTER UPDATE OF {} ON {} BEGIN \
             UPDATE {} SET {} WHERE rowid = new.{}; END",
            config.update_trigger,
            column_list,
            config.source_table,
            config.virtual_table,
            update_assignments,
            rowid_column,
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
        db.execute_unprepared(&sql)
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
    manager.get_connection().execute_unprepared(&sql).await?;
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
    ] {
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

/// Unquoted SQL identifiers: ASCII letters, digits and `_`, not starting with a digit (an
/// all-digit name would render as a numeric literal, for example `SELECT 123` in a backfill).
fn validate_identifier(identifier: &str) -> Result<(), DbErr> {
    if identifier
        .bytes()
        .next()
        .is_some_and(|first| !first.is_ascii_digit())
        && identifier
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Ok(());
    }
    Err(DbErr::Custom(format!(
        "invalid migration search identifier: {identifier:?}"
    )))
}

#[cfg(test)]
mod tests {
    use sea_orm_migration::sea_query::PostgresQueryBuilder;

    use super::*;

    fn config<'a>(columns: &'a [&'a str]) -> SqliteFtsConfig<'a> {
        SqliteFtsConfig {
            virtual_table: "files_name_fts",
            source_table: "files",
            columns,
            insert_trigger: "files_name_fts_ai",
            delete_trigger: "files_name_fts_ad",
            update_trigger: "files_name_fts_au",
        }
    }

    #[test]
    fn sqlite_fts_statements_cover_create_backfill_triggers_and_drop() {
        let columns = ["name", "description"];
        let up = sqlite_fts_up_statements(&config(&columns)).unwrap();
        assert_eq!(up.len(), 6);
        assert!(up[0].contains("USING fts5(name, description, tokenize='trigram')"));
        assert!(up[2].contains("SELECT id, name, description FROM files"));
        assert!(up[3].contains("VALUES (new.id, new.name, new.description)"));
        assert!(up[5].contains("name = new.name, description = new.description"));

        let down = sqlite_fts_down_statements(&config(&columns)).unwrap();
        assert_eq!(down.len(), 4);
        assert_eq!(down[3], "DROP TABLE IF EXISTS files_name_fts");
    }

    fn user_profiles_config() -> SqliteFtsConfig<'static> {
        SqliteFtsConfig {
            virtual_table: "user_profiles_search_fts",
            source_table: "user_profiles",
            columns: &["display_name"],
            insert_trigger: "user_profiles_search_fts_ai",
            delete_trigger: "user_profiles_search_fts_ad",
            update_trigger: "user_profiles_search_fts_au",
        }
    }

    #[test]
    fn sqlite_fts_statements_key_backfill_and_triggers_by_the_rowid_column() {
        let up = sqlite_fts_up_statements_with_rowid(&user_profiles_config(), "user_id").unwrap();
        assert_eq!(
            up[2],
            "INSERT INTO user_profiles_search_fts(rowid, display_name) \
             SELECT user_id, display_name FROM user_profiles"
        );
        assert!(up[3].ends_with("VALUES (new.user_id, new.display_name); END"));
        assert!(up[4].ends_with("WHERE rowid = old.user_id; END"));
        assert!(up[5].ends_with("WHERE rowid = new.user_id; END"));
        for statement in &up {
            assert!(!statement.contains(".id"), "{statement}");
            assert!(!statement.contains("SELECT id"), "{statement}");
        }
    }

    #[test]
    fn sqlite_fts_rejects_an_unsafe_or_empty_rowid_column() {
        for rowid_column in [
            "",
            "123",
            "1user_id",
            "user_id; DROP TABLE users",
            "user-id",
            "new.user_id",
        ] {
            assert!(
                sqlite_fts_up_statements_with_rowid(&user_profiles_config(), rowid_column).is_err(),
                "{rowid_column:?}"
            );
        }
    }

    #[test]
    fn sqlite_fts_default_rowid_column_is_id() {
        let columns = ["name"];
        assert_eq!(
            sqlite_fts_up_statements(&config(&columns)).unwrap(),
            sqlite_fts_up_statements_with_rowid(&config(&columns), "id").unwrap()
        );
    }

    /// The generated statements against a real `SQLite`: backfill, insert,
    /// update and delete stay in sync with a table keyed by `user_id`.
    #[tokio::test]
    async fn sqlite_fts_with_custom_rowid_column_stays_in_sync() {
        use sea_orm_migration::sea_orm::{Database, Statement};

        let db = Database::connect("sqlite::memory:").await.unwrap();
        let backend = db.get_database_backend();
        db.execute_unprepared(
            "CREATE TABLE user_profiles (user_id INTEGER PRIMARY KEY, display_name TEXT NOT NULL)",
        )
        .await
        .unwrap();
        db.execute_unprepared("INSERT INTO user_profiles VALUES (41, 'Existing Steve')")
            .await
            .unwrap();
        for statement in
            sqlite_fts_up_statements_with_rowid(&user_profiles_config(), "user_id").unwrap()
        {
            db.execute_unprepared(&statement).await.unwrap();
        }
        let matches = |query: &'static str| {
            let db = db.clone();
            async move {
                db.query_all_raw(Statement::from_string(
                    backend,
                    format!(
                        "SELECT user_id FROM user_profiles WHERE user_id IN \
                         (SELECT rowid FROM user_profiles_search_fts \
                         WHERE user_profiles_search_fts MATCH '{query}') ORDER BY user_id"
                    ),
                ))
                .await
                .unwrap()
                .iter()
                .map(|row| row.try_get_by_index::<i64>(0).unwrap())
                .collect::<Vec<_>>()
            }
        };
        assert_eq!(matches("Steve").await, [41], "backfill uses user_id");

        db.execute_unprepared("INSERT INTO user_profiles VALUES (7, 'Alex Builder')")
            .await
            .unwrap();
        assert_eq!(matches("Builder").await, [7], "insert trigger");

        db.execute_unprepared(
            "UPDATE user_profiles SET display_name = 'Alex Miner' WHERE user_id = 7",
        )
        .await
        .unwrap();
        assert_eq!(
            matches("Builder").await,
            Vec::<i64>::new(),
            "update trigger"
        );
        assert_eq!(matches("Miner").await, [7]);

        db.execute_unprepared("DELETE FROM user_profiles WHERE user_id = 41")
            .await
            .unwrap();
        assert_eq!(matches("Steve").await, Vec::<i64>::new(), "delete trigger");

        for statement in sqlite_fts_down_statements(&user_profiles_config()).unwrap() {
            db.execute_unprepared(&statement).await.unwrap();
        }
    }

    #[test]
    fn search_statement_builders_reject_empty_and_unsafe_identifiers() {
        assert!(sqlite_fts_up_statements(&config(&[])).is_err());
        assert!(mysql_fulltext_index_sql("idx-name", "files", &["name"]).is_err());
        assert!(
            mysql_fulltext_index_sql("idx_name", "files; DROP TABLE users", &["name"]).is_err()
        );
        assert!(mysql_fulltext_index_sql("idx_name", "files", &["name`, secret"]).is_err());
    }

    #[test]
    fn backend_search_index_builders_render_expected_sql() {
        let postgres = postgres_trigram_index("idx_files_name", "files", "name")
            .to_string(PostgresQueryBuilder);
        assert!(postgres.contains("USING GIN"));
        assert!(postgres.contains("gin_trgm_ops"));

        let drop = postgres_drop_index("idx_files_name").to_string(PostgresQueryBuilder);
        assert_eq!(drop, "DROP INDEX IF EXISTS \"idx_files_name\"");

        let mysql = mysql_fulltext_index_sql("idx_files_name", "files", &["name"]).unwrap();
        assert_eq!(
            mysql,
            "CREATE FULLTEXT INDEX idx_files_name ON files (name) WITH PARSER ngram"
        );
    }
    #[test]
    fn postgres_identifiers_escape_quotes_without_losing_valid_names() {
        let name = "idx\"; SELECT 1; --";
        let sql = postgres_drop_index(name).to_string(PostgresQueryBuilder);
        assert_eq!(sql, "DROP INDEX IF EXISTS \"idx\"\"; SELECT 1; --\"");
        let sql = postgres_trigram_index(name, "files", "name").to_string(PostgresQueryBuilder);
        assert!(sql.contains("\"idx\"\"; SELECT 1; --\""));
    }
}
