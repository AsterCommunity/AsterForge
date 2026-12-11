#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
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

/// The FTS5 probe refuses an `SQLite` without FTS5, or older than the `trigram` tokenizer, and
/// names what is missing (#611).
#[test]
fn fts5_refusal_names_what_is_missing() {
    assert_eq!(fts5_refusal(Fts5::Compiled, "3.34.0"), None);
    assert_eq!(fts5_refusal(Fts5::Compiled, "3.46.1"), None);
    assert_eq!(fts5_refusal(Fts5::Compiled, "4.0"), None);
    let no_fts5 = fts5_refusal(Fts5::Missing, "3.46.1").expect("refused");
    assert!(no_fts5.contains("ENABLE_FTS5"), "{no_fts5}");
    assert!(no_fts5.contains("3.46.1"), "{no_fts5}");
    for old in ["3.33.9", "3.8", "unknown"] {
        let refusal = fts5_refusal(Fts5::Compiled, old).expect("refused");
        assert!(refusal.contains("3.34.0"), "{refusal}");
        assert!(refusal.contains(old), "{refusal}");
    }
    let unreadable = fts5_refusal(Fts5::Compiled, "unknown").expect("refused");
    assert!(unreadable.contains("could not be read"), "{unreadable}");
    let old = fts5_refusal(Fts5::Compiled, "3.33.9").expect("refused");
    assert!(old.contains("upgrade SQLite"), "{old}");
}

/// On the bundled `SQLite`, the probe passes and the search is created and backfilled; a failed
/// statement then returns the driver's own error, with its classification, never a
/// `DbErr::Custom` or `DbErr::Migration` string (#611).
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn create_sqlite_fts_creates_and_passes_driver_errors_through() {
    use aster_forge_db::ExecuteSql as _;

    let db = sea_orm_migration::sea_orm::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    db.execute_sql("CREATE TABLE files (id INTEGER PRIMARY KEY, name TEXT)")
        .await
        .unwrap();
    db.execute_sql("INSERT INTO files (id, name) VALUES (1, 'alpha')")
        .await
        .unwrap();
    let manager = SchemaManager::new(&db);
    let columns = ["name"];
    create_sqlite_fts(&manager, &[config(&columns)])
        .await
        .expect("the bundled SQLite has FTS5 and trigram");
    let found = db
        .query_one_raw(sea_orm_migration::sea_orm::Statement::from_string(
            sea_orm_migration::sea_orm::DatabaseBackend::Sqlite,
            "SELECT rowid FROM files_name_fts WHERE files_name_fts MATCH 'lph'",
        ))
        .await
        .unwrap();
    assert!(found.is_some(), "the backfill indexed the existing row");

    let missing = SqliteFtsConfig {
        source_table: "missing_table",
        virtual_table: "missing_fts",
        ..config(&columns)
    };
    let error = create_sqlite_fts(&manager, &[missing]).await.unwrap_err();
    assert!(
        !matches!(error, DbErr::Custom(_) | DbErr::Migration(_)),
        "{error:?}"
    );
    drop_sqlite_fts(&manager, &[config(&columns)])
        .await
        .expect("dropped");
}

/// The probe is wired in: on `SQLite`, `create_sqlite_fts` runs the FTS5 probe (a `SELECT`) before
/// any statement that creates something, so an `SQLite` without FTS5 is refused before it
/// changes anything (#611).
#[cfg(all(feature = "sqlite", feature = "test-support"))]
#[tokio::test]
async fn create_sqlite_fts_probes_before_creating_anything() {
    use aster_forge_db::testing::statement_log::{LoggedStatement, StatementLog};
    use aster_forge_db::{DbQueryKind, ExecuteSql as _};

    let log = std::sync::Arc::new(StatementLog::default());
    let handles = aster_forge_db::DatabaseConfig {
        url: "sqlite::memory:".into(),
        pool_size: 1,
        retry_count: 0,
    }
    .opener()
    .metrics(log.clone())
    .open()
    .await
    .unwrap();
    let db = handles.writer();
    db.execute_sql("CREATE TABLE files (id INTEGER PRIMARY KEY, name TEXT)")
        .await
        .unwrap();
    log.clear();
    let columns = ["name"];
    create_sqlite_fts(&SchemaManager::new(db), &[config(&columns)])
        .await
        .unwrap();
    let statements = log.take();
    assert_eq!(
        statements.first(),
        Some(&LoggedStatement::Succeeded(DbQueryKind::Select)),
        "the probe runs first: {statements:?}"
    );
    assert!(
        statements[1..]
            .iter()
            .all(|statement| *statement != LoggedStatement::Succeeded(DbQueryKind::Select)),
        "one probe, then the creation: {statements:?}"
    );
}

/// On another backend `create_sqlite_fts` refuses by type before the probe, not with the
/// driver's "no such function".
#[test]
fn another_backend_is_refused_before_the_probe() {
    use sea_orm_migration::sea_orm::DatabaseBackend;

    assert!(require_sqlite(DatabaseBackend::Sqlite).is_ok());
    for backend in [DatabaseBackend::Postgres, DatabaseBackend::MySql] {
        let error = require_sqlite(backend).unwrap_err();
        assert!(
            matches!(&error, DbErr::Migration(text) if text.contains("needs an SQLite connection")),
            "{error:?}"
        );
    }
}
