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

#[cfg(feature = "sqlite")]
async fn query_ids(db: &sea_orm_migration::sea_orm::DatabaseConnection, sql: String) -> Vec<i64> {
    use sea_orm_migration::sea_orm::Statement;

    db.query_all_raw(Statement::from_string(db.get_database_backend(), sql))
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get_by_index::<i64>(0).unwrap())
        .collect()
}

/// Source rows whose key is a matching FTS rowid.
#[cfg(feature = "sqlite")]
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
#[cfg(feature = "sqlite")]
async fn fts_rowids(db: &sea_orm_migration::sea_orm::DatabaseConnection, query: &str) -> Vec<i64> {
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
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_fts_with_custom_rowid_column_stays_in_sync() {
    use sea_orm_migration::sea_orm::Database;

    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.execute_sql(
        "CREATE TABLE user_profiles (user_id INTEGER PRIMARY KEY, display_name TEXT NOT NULL)",
    )
    .await
    .unwrap();
    db.execute_sql("INSERT INTO user_profiles VALUES (41, 'Existing Steve')")
        .await
        .unwrap();
    for statement in
        sqlite_fts_up_statements_with_rowid(&user_profiles_config(), "user_id").unwrap()
    {
        db.execute_sql(&statement).await.unwrap();
    }
    assert_eq!(matches(&db, "Steve").await, [41], "backfill uses user_id");

    db.execute_sql("INSERT INTO user_profiles VALUES (7, 'Alex Builder')")
        .await
        .unwrap();
    assert_eq!(matches(&db, "Builder").await, [7], "insert trigger");

    db.execute_sql("UPDATE user_profiles SET display_name = 'Alex Miner' WHERE user_id = 7")
        .await
        .unwrap();
    assert_eq!(
        matches(&db, "Builder").await,
        Vec::<i64>::new(),
        "update trigger"
    );
    assert_eq!(matches(&db, "Miner").await, [7]);

    db.execute_sql("UPDATE user_profiles SET user_id = 8 WHERE user_id = 7")
        .await
        .unwrap();
    assert_eq!(
        fts_rowids(&db, "Miner").await,
        [8],
        "a key-only update re-keys the row"
    );
    assert_eq!(matches(&db, "Miner").await, [8]);

    db.execute_sql(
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

    db.execute_sql("UPDATE user_profiles SET display_name = 'Alex Smith' WHERE user_id = 9")
        .await
        .unwrap();
    assert_eq!(
        fts_rowids(&db, "Smith").await,
        [9],
        "text-only update keeps the key"
    );

    // An INTEGER PRIMARY KEY changed through its rowid alias (`UPDATE OF user_id` misses it).
    db.execute_sql("UPDATE user_profiles SET rowid = 42 WHERE user_id = 9")
        .await
        .unwrap();
    assert_eq!(
        fts_rowids(&db, "Smith").await,
        [42],
        "rowid-alias update re-keys"
    );
    assert_eq!(matches(&db, "Smith").await, [42]);
    db.execute_sql("UPDATE user_profiles SET user_id = 42 WHERE user_id = 42")
        .await
        .unwrap();
    assert_eq!(
        fts_rowids(&db, "Smith").await,
        [42],
        "a no-op update changes nothing"
    );
    assert_eq!(fts_rowids(&db, "Digger").await, Vec::<i64>::new());

    db.execute_sql("DELETE FROM user_profiles WHERE user_id = 41")
        .await
        .unwrap();
    assert_eq!(
        matches(&db, "Steve").await,
        Vec::<i64>::new(),
        "delete trigger"
    );

    for statement in sqlite_fts_down_statements(&user_profiles_config()).unwrap() {
        db.execute_sql(&statement).await.unwrap();
    }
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
