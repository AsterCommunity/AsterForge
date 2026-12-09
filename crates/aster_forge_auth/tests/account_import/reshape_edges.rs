//! The reshape's edges: which indexes survive, both `PostgreSQL` id forms, what the `SQLite`
//! rebuild refuses or carries, and a kill inside `run_product_migrations`.

use aster_forge_auth::ACCOUNT_PROFILES_TABLE;
use aster_forge_auth::accounts::import::{AccountImportError, ReshapeOutcome};
use aster_forge_db_migration::test_support::{SchemaCapture, capture_schema};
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
        "idx_users_email_role",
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

/// On `SQLite` the rebuild refuses what it would lose (a `CHECK`, a view or another table's trigger
/// naming the table), listing each, and changes nothing; a unique constraint over kept columns is
/// carried.
pub(super) async fn the_sqlite_rebuild_refuses_what_it_would_lose(backend: Backend) {
    let (database, db) = open(backend, Shape::Drive).await;
    if db.get_database_backend() != DatabaseBackend::Sqlite {
        close(database, db).await;
        return;
    }
    create_children(&db).await;
    seed_family(&db).await;
    import(Shape::Drive)
        .run(&SchemaManager::new(&db))
        .await
        .expect("import");
    let migration = independent_connections(&database, 1).await.remove(0);
    execute(&migration, "PRAGMA foreign_keys = OFF").await;
    let reshape = async || {
        import(Shape::Drive)
            .reshape(&SchemaManager::new(&migration))
            .await
    };
    for (setup, undo, expected) in [
        (
            "CREATE VIEW admins AS SELECT id FROM users WHERE role = 'admin'",
            "DROP VIEW admins",
            "view admins names users",
        ),
        (
            "CREATE TRIGGER files_touch AFTER INSERT ON files BEGIN \
             UPDATE users SET role = role WHERE id = NEW.owner_id; END",
            "DROP TRIGGER files_touch",
            "trigger files_touch names users",
        ),
        (
            "ALTER TABLE users ADD COLUMN quota INTEGER CHECK (quota >= 0)",
            "ALTER TABLE users DROP COLUMN quota",
            "a CHECK constraint",
        ),
    ] {
        execute(&migration, setup).await;
        let refused = reshape().await;
        assert!(
            matches!(
                &refused,
                Err(AccountImportError::UnsupportedOnSqlite { what, .. })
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
        execute(&migration, undo).await;
    }

    // A unique index over kept columns survives the rebuild.
    execute(
        &migration,
        "CREATE UNIQUE INDEX idx_users_group_role ON users (policy_group_id, role)",
    )
    .await;
    assert_eq!(reshape().await.expect("reshape"), ReshapeOutcome::Reshaped);
    migration.close().await.expect("close");
    assert!(
        profile_indexes(&db)
            .await
            .contains(&"idx_users_group_role".to_owned())
    );
    close(database, db).await;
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
