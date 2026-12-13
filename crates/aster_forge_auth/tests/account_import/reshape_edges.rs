//! The reshape's edges: which indexes survive, both `PostgreSQL` id forms, what the `SQLite`
//! rebuild refuses or carries, and a kill inside `run_product_migrations`.
#![expect(
    clippy::future_not_send,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_auth::ACCOUNT_PROFILES_TABLE;
use aster_forge_auth::accounts::import::{AccountImportError, ReshapeOutcome};
use aster_forge_db_migration::testing::{SchemaCapture, capture_schema};
use sea_orm::DatabaseBackend;

use super::reshape::{Adopt, create_children, id_has_counter, seed_family};
use super::*;

/// The profile table's index names, sorted (not the primary key or the account key's own).
async fn profile_indexes(db: &DatabaseConnection) -> Vec<String> {
    let sql = match db.get_database_backend() {
        DatabaseBackend::Postgres => format!(
            "SELECT indexname FROM pg_indexes WHERE tablename = '{ACCOUNT_PROFILES_TABLE}' \
             AND indexname NOT LIKE '%_pkey' ORDER BY 1"
        ),
        DatabaseBackend::MySql => format!(
            "SELECT DISTINCT INDEX_NAME FROM information_schema.STATISTICS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{ACCOUNT_PROFILES_TABLE}' \
             AND INDEX_NAME NOT IN ('PRIMARY', 'fk_account_profiles_account', \
             'fk_users_policy_group') ORDER BY 1"
        ),
        _ => format!(
            "SELECT name FROM sqlite_master WHERE type = 'index' \
             AND tbl_name = '{ACCOUNT_PROFILES_TABLE}' AND sql IS NOT NULL ORDER BY 1"
        ),
    };
    db.query_all_raw(Statement::from_string(db.get_database_backend(), sql))
        .await
        .expect("catalog")
        .iter()
        .map(|row| row.try_get_by_index::<String>(0).expect("name"))
        .collect()
}

/// The schema an uninterrupted adoption leaves, as each backend reports it.
pub(super) async fn adopted_schema(db: &DatabaseConnection) -> Vec<SchemaCapture> {
    let mut captures = Vec::new();
    for table in [ACCOUNT_PROFILES_TABLE, "files", "shares"] {
        captures.push(capture_schema(db, table).await);
    }
    captures
}

/// An index on kept columns survives; one that held a moved column is gone, also one over a moved
/// and a kept column, unique or not (`MySQL` alone would keep it on the kept column).
pub(super) async fn only_indexes_on_kept_columns_survive(backend: Backend) {
    let (database, db) = open(backend, Shape::Drive).await;
    create_children(&db).await;
    seed_family(&db).await;
    let manager = SchemaManager::new(&db);
    import(Shape::Drive).run(&manager).await.expect("import");
    let migration = independent_connections(&database, 1).await.remove(0);
    if backend_is_sqlite(&migration) {
        execute(&migration, "PRAGMA foreign_keys = OFF").await;
    }
    import(Shape::Drive)
        .reshape(&SchemaManager::new(&migration))
        .await
        .expect("reshape");
    migration.close().await.expect("close");
    let indexes = profile_indexes(&db).await;
    assert!(
        indexes.contains(&"idx_users_role".to_owned()),
        "{indexes:?}"
    );
    for gone in [
        "idx_users_username",
        "idx_users_status_created",
        "idx_users_version_id",
    ] {
        assert!(
            !indexes.contains(&gone.to_owned()),
            "{gone} is gone: {indexes:?}"
        );
    }
    // The column's own unique constraint (inline in the legacy table) is kept.
    execute(
        &db,
        &format!("UPDATE {ACCOUNT_PROFILES_TABLE} SET nickname = 'same' WHERE id = 1"),
    )
    .await;
    assert!(
        db.execute_sql(&format!(
            "UPDATE {ACCOUNT_PROFILES_TABLE} SET nickname = 'same' WHERE id = 2"
        ))
        .await
        .is_err(),
        "the kept column stays unique"
    );
    close(database, db).await;
}

/// `PostgreSQL` ids come as an identity column or a serial one (`bigserial`, a default drawing
/// from an owned sequence); each loses its counter. A default from a sequence `id` does not own
/// is dropped and the sequence kept.
pub(super) async fn both_postgres_id_forms_lose_their_counter(backend: Backend) {
    let (database, db) = open(backend, Shape::Drive).await;
    if db.get_database_backend() != DatabaseBackend::Postgres {
        close(database, db).await;
        return;
    }
    close(database, db).await;
    for form in ["identity", "serial", "unowned"] {
        let (database, db) = open(backend, Shape::Drive).await;
        create_children(&db).await;
        seed_family(&db).await;
        // The fixture's id is an identity; turn it into the form under test.
        let convert = match form {
            "identity" => Vec::new(),
            "serial" => vec![
                "ALTER TABLE users ALTER COLUMN id DROP IDENTITY",
                "CREATE SEQUENCE users_id_seq OWNED BY users.id",
                "ALTER TABLE users ALTER COLUMN id SET DEFAULT nextval('users_id_seq')",
            ],
            _ => vec![
                "ALTER TABLE users ALTER COLUMN id DROP IDENTITY",
                "CREATE SEQUENCE shared_ids",
                "ALTER TABLE users ALTER COLUMN id SET DEFAULT nextval('shared_ids')",
            ],
        };
        for sql in convert {
            execute(&db, sql).await;
        }
        let manager = SchemaManager::new(&db);
        import(Shape::Drive).run(&manager).await.expect("import");
        assert_eq!(
            import(Shape::Drive)
                .reshape(&manager)
                .await
                .expect("reshape"),
            ReshapeOutcome::Reshaped,
            "{form}"
        );
        assert!(!id_has_counter(&db).await, "{form}: no counter left");
        assert_eq!(
            scalar::<Option<String>>(
                &db,
                &format!(
                    "SELECT column_default FROM information_schema.columns \
                     WHERE table_name = '{ACCOUNT_PROFILES_TABLE}' AND column_name = 'id'"
                ),
            )
            .await,
            Some(None),
            "{form}: no default left"
        );
        if form == "unowned" {
            assert_eq!(
                scalar::<i64>(
                    &db,
                    "SELECT CAST(COUNT(*) AS BIGINT) FROM pg_class WHERE relname = 'shared_ids'"
                )
                .await,
                Some(1),
                "a sequence id does not own stays"
            );
        }
        close(database, db).await;
    }
}

/// A legacy database after the account import, with a one-connection pool to reshape on (on
/// `SQLite` without foreign key enforcement, as a product migration runs).
async fn imported(backend: Backend) -> (TestDatabase, DatabaseConnection, DatabaseConnection) {
    let (database, db) = open(backend, Shape::Drive).await;
    create_children(&db).await;
    seed_family(&db).await;
    import(Shape::Drive)
        .run(&SchemaManager::new(&db))
        .await
        .expect("import");
    let migration = independent_connections(&database, 1).await.remove(0);
    if backend_is_sqlite(&migration) {
        execute(&migration, "PRAGMA foreign_keys = OFF").await;
    }
    (database, db, migration)
}

/// Runs `setup` on a fresh imported database, then the reshape, which must refuse with `expected`
/// among what it lists and change nothing.
async fn refused_with(backend: Backend, setup: &[&str], expected: &str) {
    let (database, db, migration) = imported(backend).await;
    for sql in setup {
        execute(&migration, sql).await;
    }
    let refused = import(Shape::Drive)
        .reshape(&SchemaManager::new(&migration))
        .await;
    assert!(
        matches!(
            &refused,
            Err(AccountImportError::ReshapeUnsupported { what, .. })
                if what.iter().any(|found| found == expected)
        ),
        "{expected}: {refused:?}"
    );
    assert!(
        SchemaManager::new(&migration)
            .has_column(USERS, "password_hash")
            .await
            .expect("catalog"),
        "nothing changed"
    );
    migration.close().await.expect("close");
    close(database, db).await;
}

/// A legacy table that is rebuilt with `columns` (and the copied rows), on `SQLite`.
fn rebuilt_users(columns: &str, options: &str) -> Vec<String> {
    vec![
        format!("CREATE TABLE users_new ({columns}){options}"),
        "INSERT INTO users_new (id, password_hash, role) SELECT id, password_hash, role FROM users"
            .to_owned(),
        "DROP TABLE users".to_owned(),
        "ALTER TABLE users_new RENAME TO users".to_owned(),
    ]
}

/// Each `SQLite` refusal: the statements that set it up, and the item it lists.
fn sqlite_refusals() -> Vec<(Vec<String>, &'static str)> {
    vec![
        (
            vec!["CREATE VIEW admins AS SELECT id FROM users WHERE role = 'admin'".to_owned()],
            "view admins names users",
        ),
        (
            vec![
                "CREATE TRIGGER files_touch AFTER INSERT ON files BEGIN \
                 UPDATE users SET role = role WHERE id = NEW.owner_id; END"
                    .to_owned(),
            ],
            "trigger files_touch names users",
        ),
        (
            vec!["ALTER TABLE users ADD COLUMN quota INTEGER CHECK (quota >= 0)".to_owned()],
            "a CHECK constraint",
        ),
        (
            vec!["ALTER TABLE users ADD COLUMN motto TEXT COLLATE NOCASE".to_owned()],
            "a column collation",
        ),
        (
            vec![
                "ALTER TABLE users ADD COLUMN team INTEGER REFERENCES policy_groups (id) \
                 DEFERRABLE INITIALLY DEFERRED"
                    .to_owned(),
            ],
            "a deferrable foreign key",
        ),
        (
            vec!["ALTER TABLE users ADD COLUMN next INTEGER GENERATED ALWAYS AS (id + 1)".to_owned()],
            "a generated column",
        ),
        (
            vec!["ALTER TABLE users ADD COLUMN after INTEGER AS (id + 2)".to_owned()],
            "a generated column",
        ),
        (
            vec!["ALTER TABLE users ADD COLUMN code TEXT NOT NULL ON CONFLICT REPLACE DEFAULT ''".to_owned()],
            "an ON CONFLICT clause",
        ),
        (
            [
                vec![
                    "CREATE TABLE pairs (a INTEGER NOT NULL, b INTEGER NOT NULL, PRIMARY KEY (a, b))"
                        .to_owned(),
                ],
                rebuilt_users(
                    "id INTEGER NOT NULL PRIMARY KEY, password_hash TEXT NOT NULL, \
                     role TEXT NOT NULL, a INTEGER, b INTEGER, \
                     FOREIGN KEY (a, b) REFERENCES pairs (a, b)",
                    "",
                ),
            ]
            .concat(),
            "a foreign key over several columns (a,b)",
        ),
        (
            rebuilt_users(
                "id INTEGER NOT NULL PRIMARY KEY, password_hash TEXT NOT NULL, role TEXT NOT NULL",
                " WITHOUT ROWID",
            ),
            "a WITHOUT ROWID table",
        ),
        (
            rebuilt_users(
                "id INTEGER NOT NULL PRIMARY KEY, password_hash TEXT NOT NULL, role TEXT NOT NULL",
                " STRICT",
            ),
            "a STRICT table",
        ),
    ]
}

/// On `SQLite` the rebuild refuses what it would lose, each listed, and changes nothing; a unique
/// index over kept columns is carried.
pub(super) async fn the_sqlite_rebuild_refuses_what_it_would_lose(backend: Backend) {
    let (database, db) = open(backend, Shape::Drive).await;
    let sqlite = backend_is_sqlite(&db);
    close(database, db).await;
    if !sqlite {
        return;
    }
    for (setup, expected) in sqlite_refusals() {
        let setup: Vec<&str> = setup.iter().map(String::as_str).collect();
        refused_with(backend, &setup, expected).await;
    }

    // A unique index over kept columns survives the rebuild.
    let (database, db, migration) = imported(backend).await;
    execute(
        &migration,
        "CREATE UNIQUE INDEX idx_users_group_role ON users (policy_group_id, role)",
    )
    .await;
    assert_eq!(
        import(Shape::Drive)
            .reshape(&SchemaManager::new(&migration))
            .await
            .expect("reshape"),
        ReshapeOutcome::Reshaped
    );
    migration.close().await.expect("close");
    assert!(
        profile_indexes(&db)
            .await
            .contains(&"idx_users_group_role".to_owned())
    );
    close(database, db).await;
}

/// On `MySQL` statement 1 would fail untyped on a foreign key from a moved column (error 1828), and
/// on dropping an index a kept column's foreign key needs (error 1553): both are refused first.
pub(super) async fn mysql_refuses_keys_it_cannot_keep(backend: Backend) {
    let (database, db) = open(backend, Shape::Drive).await;
    let mysql = db.get_database_backend() == DatabaseBackend::MySql;
    close(database, db).await;
    if !mysql {
        return;
    }
    refused_with(
        backend,
        &[
            "CREATE TABLE statuses (name VARCHAR(16) NOT NULL PRIMARY KEY)",
            "INSERT INTO statuses (name) VALUES ('active'), ('disabled')",
            "ALTER TABLE users ADD CONSTRAINT fk_users_status \
             FOREIGN KEY (status) REFERENCES statuses (name)",
        ],
        "the foreign key fk_users_status on the moved column status",
    )
    .await;
    refused_with(
        backend,
        &[
            "ALTER TABLE users ADD COLUMN team_id BIGINT NULL, \
             ADD INDEX idx_users_team_email (team_id, email)",
            "ALTER TABLE users ADD CONSTRAINT fk_users_team \
             FOREIGN KEY (team_id) REFERENCES policy_groups (id)",
        ],
        "the foreign key fk_users_team, whose only index holds a moved column",
    )
    .await;
}

/// The adoption through `run_product_migrations`, killed after the reshape dropped the columns (in
/// the migration's transaction on `SQLite` and `PostgreSQL`, after a committed statement on
/// `MySQL`): the next run completes it and the schema is an uninterrupted adoption's.
pub(super) async fn an_adoption_killed_in_the_migration_run_completes(backend: Backend) {
    let (reference_database, reference) = open(backend, Shape::Drive).await;
    create_children(&reference).await;
    seed_family(&reference).await;
    adopt_through_migrations(&reference).await;
    let expected = adopted_schema(&reference).await;
    close(reference_database, reference).await;

    let (database, db) = open(backend, Shape::Drive).await;
    create_children(&db).await;
    seed_family(&db).await;
    let one = independent_connections(&database, 1).await.remove(0);
    let task_db = one.clone();
    killed_at("account_reshape.columns_dropped", async move {
        adopt_through_migrations(&task_db).await;
    })
    .await;
    one.close().await.expect("close");
    adopt_through_migrations(&db).await;
    let found = adopted_schema(&db).await;
    for (expected, found) in expected.iter().zip(&found) {
        assert_eq!(
            expected.diff(found),
            "",
            "{} after a kill in the migration run",
            expected.table()
        );
    }
    close(database, db).await;
}

/// The two adoption migrations through `run_product_migrations`.
async fn adopt_through_migrations(db: &DatabaseConnection) {
    run_product_migrations::<Adopt>(
        db,
        ForgeMigrations::new().extend(aster_forge_auth::accounts::migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(Arc::new(ManualClock::new(at(T0)))),
    )
    .await
    .expect("adopt");
}

fn backend_is_sqlite(db: &DatabaseConnection) -> bool {
    db.get_database_backend() == DatabaseBackend::Sqlite
}
