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

#[test]
fn search_statement_builders_reject_empty_and_unsafe_identifiers() {
    assert!(sqlite_fts_up_statements(&config(&[])).is_err());
    assert!(mysql_fulltext_index_sql("idx-name", "files", &["name"]).is_err());
    assert!(mysql_fulltext_index_sql("idx_name", "files; DROP TABLE users", &["name"]).is_err());
    assert!(mysql_fulltext_index_sql("idx_name", "files", &["name`, secret"]).is_err());
    // One plain-identifier rule on every backend (#514): no leading digit, at most 63 bytes.
    assert!(mysql_fulltext_index_sql("idx_name", "1files", &["name"]).is_err());
    assert!(mysql_fulltext_index_sql(&"i".repeat(64), "files", &["name"]).is_err());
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
    let postgres =
        postgres_trigram_index("idx_files_name", "files", "name").to_string(PostgresQueryBuilder);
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

/// A failed statement returns the driver's own error, with its classification, not a
/// `DbErr::Custom` string; the context goes to a WARN line (#611).
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_failed_sqlite_statement_keeps_the_driver_error() {
    use aster_forge_logging::test_support::CapturedLogs;

    let db = sea_orm_migration::sea_orm::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    let manager = SchemaManager::new(&db);
    let logs = CapturedLogs::new();
    let error = logs
        .capture_future(execute_sqlite_statements(
            &manager,
            [
                "CREATE TABLE t (id INTEGER)".to_owned(),
                "CREATE TABLE t (id INTEGER)".to_owned(),
            ],
            "the operator's next step",
        ))
        .await
        .unwrap_err();
    assert!(!matches!(error, DbErr::Custom(_)), "{error:?}");
    assert!(
        !error.to_string().contains("the operator's next step"),
        "{error}"
    );
    let warned = logs
        .events()
        .into_iter()
        .any(|event| event.field("context") == Some("the operator's next step"));
    assert!(warned, "{}", logs.text());
}
