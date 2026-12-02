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
        assert!(up[5].contains(
            "AFTER UPDATE ON user_profiles WHEN old.user_id IS NOT new.user_id \
             OR old.display_name IS NOT new.display_name BEGIN"
        ));
        assert!(up[5].contains("DELETE FROM user_profiles_search_fts WHERE rowid = old.user_id;"));
        assert!(up[5].ends_with("VALUES (new.user_id, new.display_name); END"));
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
    fn sqlite_fts_default_statements_stay_byte_identical() {
        // Shipped product migrations replay this SQL on fresh databases: it must never change.
        let columns = ["name", "description"];
        assert_eq!(
            sqlite_fts_up_statements(&config(&columns)).unwrap(),
            [
                "CREATE VIRTUAL TABLE IF NOT EXISTS files_name_fts USING fts5(name, description, \
                 tokenize='trigram')",
                "DELETE FROM files_name_fts",
                "INSERT INTO files_name_fts(rowid, name, description) \
                 SELECT id, name, description FROM files",
                "CREATE TRIGGER IF NOT EXISTS files_name_fts_ai AFTER INSERT ON files BEGIN \
                 INSERT INTO files_name_fts(rowid, name, description) \
                 VALUES (new.id, new.name, new.description); END",
                "CREATE TRIGGER IF NOT EXISTS files_name_fts_ad AFTER DELETE ON files BEGIN \
                 DELETE FROM files_name_fts WHERE rowid = old.id; END",
                "CREATE TRIGGER IF NOT EXISTS files_name_fts_au AFTER UPDATE OF name, description \
                 ON files BEGIN UPDATE files_name_fts SET name = new.name, \
                 description = new.description WHERE rowid = new.id; END",
            ]
        );
    }

    async fn query_ids(
        db: &sea_orm_migration::sea_orm::DatabaseConnection,
        sql: String,
    ) -> Vec<i64> {
        use sea_orm_migration::sea_orm::Statement;

        db.query_all_raw(Statement::from_string(db.get_database_backend(), sql))
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get_by_index::<i64>(0).unwrap())
            .collect()
    }

    /// Source rows whose key is a matching FTS rowid.
    async fn matches(db: &sea_orm_migration::sea_orm::DatabaseConnection, query: &str) -> Vec<i64> {
        query_ids(
            db,
            format!(
                "SELECT user_id FROM user_profiles WHERE user_id IN \
                 (SELECT rowid FROM user_profiles_search_fts \
                 WHERE user_profiles_search_fts MATCH '{query}') ORDER BY user_id"
            ),
        )
        .await
    }

    /// The FTS rows themselves, by rowid: a stale key would hide from [`matches`].
    async fn fts_rowids(
        db: &sea_orm_migration::sea_orm::DatabaseConnection,
        query: &str,
    ) -> Vec<i64> {
        query_ids(
            db,
            format!(
                "SELECT rowid FROM user_profiles_search_fts \
                 WHERE user_profiles_search_fts MATCH '{query}' ORDER BY rowid"
            ),
        )
        .await
    }

    /// The generated statements against a real `SQLite`: backfill, insert,
    /// update and delete stay in sync with a table keyed by `user_id`.
    #[tokio::test]
    async fn sqlite_fts_with_custom_rowid_column_stays_in_sync() {
        use sea_orm_migration::sea_orm::Database;

        let db = Database::connect("sqlite::memory:").await.unwrap();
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
        assert_eq!(matches(&db, "Steve").await, [41], "backfill uses user_id");

        db.execute_unprepared("INSERT INTO user_profiles VALUES (7, 'Alex Builder')")
            .await
            .unwrap();
        assert_eq!(matches(&db, "Builder").await, [7], "insert trigger");

        db.execute_unprepared(
            "UPDATE user_profiles SET display_name = 'Alex Miner' WHERE user_id = 7",
        )
        .await
        .unwrap();
        assert_eq!(
            matches(&db, "Builder").await,
            Vec::<i64>::new(),
            "update trigger"
        );
        assert_eq!(matches(&db, "Miner").await, [7]);

        db.execute_unprepared("UPDATE user_profiles SET user_id = 8 WHERE user_id = 7")
            .await
            .unwrap();
        assert_eq!(
            fts_rowids(&db, "Miner").await,
            [8],
            "a key-only update re-keys the row"
        );
        assert_eq!(matches(&db, "Miner").await, [8]);

        db.execute_unprepared(
            "UPDATE user_profiles SET user_id = 9, display_name = 'Alex Digger' WHERE user_id = 8",
        )
        .await
        .unwrap();
        assert_eq!(fts_rowids(&db, "Miner").await, Vec::<i64>::new());
        assert_eq!(
            fts_rowids(&db, "Digger").await,
            [9],
            "key and text change together"
        );

        db.execute_unprepared(
            "UPDATE user_profiles SET display_name = 'Alex Smith' WHERE user_id = 9",
        )
        .await
        .unwrap();
        assert_eq!(
            fts_rowids(&db, "Smith").await,
            [9],
            "text-only update keeps the key"
        );

        // An INTEGER PRIMARY KEY changed through its rowid alias (`UPDATE OF user_id` misses it).
        db.execute_unprepared("UPDATE user_profiles SET rowid = 42 WHERE user_id = 9")
            .await
            .unwrap();
        assert_eq!(
            fts_rowids(&db, "Smith").await,
            [42],
            "rowid-alias update re-keys"
        );
        assert_eq!(matches(&db, "Smith").await, [42]);
        db.execute_unprepared("UPDATE user_profiles SET user_id = 42 WHERE user_id = 42")
            .await
            .unwrap();
        assert_eq!(
            fts_rowids(&db, "Smith").await,
            [42],
            "a no-op update changes nothing"
        );
        assert_eq!(fts_rowids(&db, "Digger").await, Vec::<i64>::new());

        db.execute_unprepared("DELETE FROM user_profiles WHERE user_id = 41")
            .await
            .unwrap();
        assert_eq!(
            matches(&db, "Steve").await,
            Vec::<i64>::new(),
            "delete trigger"
        );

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
        // MySQL accepts unquoted names with a leading digit; only SQLite FTS names may not.
        assert!(mysql_fulltext_index_sql("idx_name", "1files", &["name"]).is_ok());
        assert!(mysql_fulltext_index_sql("123", "files", &["name"]).is_err());
        assert!(mysql_fulltext_index_sql("idx_name", "456", &["name"]).is_err());
        assert!(mysql_fulltext_index_sql("idx_name", "files", &["789"]).is_err());
        let digit_table = SqliteFtsConfig {
            source_table: "1files",
            ..config(&["name"])
        };
        assert!(sqlite_fts_up_statements(&digit_table).is_err());
        assert!(sqlite_fts_up_statements(&config(&["1name"])).is_err());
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
