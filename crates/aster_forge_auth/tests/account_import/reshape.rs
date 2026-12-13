//! The reshape: the legacy users table becomes the profile table, keyed by the account, and every
//! key around it still holds.
#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_auth::ACCOUNT_PROFILES_TABLE;
use aster_forge_auth::accounts::import::{
    AccountImportError, AccountImportOutcome, ReshapeOutcome,
};

use aster_forge_db::testing::interleave::Scenario;
use sea_orm::DatabaseBackend;

use super::*;

/// Files a user owns (deleted with the user) and shares a user created (kept, the creator
/// cleared): the product's tables that reference the legacy users.
pub(super) async fn create_children(db: &DatabaseConnection) {
    let id = || {
        ColumnDef::new(Alias::new("id"))
            .big_integer()
            .not_null()
            .primary_key()
            .to_owned()
    };
    for (table, column, nullable, action) in [
        ("files", "owner_id", false, ForeignKeyAction::Cascade),
        ("shares", "created_by", true, ForeignKeyAction::SetNull),
    ] {
        let mut referencing = ColumnDef::new(Alias::new(column));
        referencing.big_integer();
        if nullable {
            referencing.null();
        } else {
            referencing.not_null();
        }
        db.execute(
            Table::create()
                .table(Alias::new(table))
                .col(id())
                .col(referencing)
                .foreign_key(
                    ForeignKey::create()
                        .name(format!("fk_{table}_{column}"))
                        .from(Alias::new(table), Alias::new(column))
                        .to(Alias::new(USERS), Alias::new("id"))
                        .on_delete(action),
                ),
        )
        .await
        .expect("a child table");
    }
}

/// Legacy users 1 and 2 in group 1, user 1 owning file 10 and having created share 20.
pub(super) async fn seed_family(db: &DatabaseConnection) {
    execute(db, &format!("INSERT INTO {GROUPS} (id) VALUES (1)")).await;
    seed(
        db,
        Shape::Drive,
        &[Legacy::new(1, "anna"), Legacy::new(2, "bert")],
    )
    .await;
    execute(
        db,
        &format!("UPDATE {USERS} SET policy_group_id = 1, role = 'admin' WHERE id = 1"),
    )
    .await;
    execute(db, "INSERT INTO files (id, owner_id) VALUES (10, 1)").await;
    execute(db, "INSERT INTO shares (id, created_by) VALUES (20, 1)").await;
}

/// The product's adoption, each step its own recorded migration: the account import, then the
/// reshape.
pub(super) struct Adopt;

struct ImportAccounts;
struct Reshape;

impl MigrationName for ImportAccounts {
    fn name(&self) -> &'static str {
        "m20261210_000001_import_accounts"
    }
}

impl MigrationName for Reshape {
    fn name(&self) -> &'static str {
        "m20261210_000002_reshape_users"
    }
}

#[sea_orm_migration::async_trait::async_trait]
impl MigrationTrait for ImportAccounts {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        import(Shape::Drive).run(manager).await?;
        Ok(())
    }
}

#[sea_orm_migration::async_trait::async_trait]
impl MigrationTrait for Reshape {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        import(Shape::Drive).reshape(manager).await?;
        Ok(())
    }
}

impl MigratorTrait for Adopt {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(ImportAccounts), Box::new(Reshape)]
    }
}

/// The adoption through `run_product_migrations` (on `SQLite` it runs with foreign keys off):
/// the profile table has the kept columns and no moved ones, its id references the account and
/// has no counter, and the product's keys to it and from it still hold. A second run finds
/// nothing to do.
pub(super) async fn the_profile_table_keeps_every_key(backend: Backend) {
    let (database, db) = open(backend, Shape::Drive).await;
    create_children(&db).await;
    seed_family(&db).await;
    run_product_migrations::<Adopt>(
        &db,
        ForgeMigrations::new().extend(aster_forge_auth::accounts::migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(Arc::new(ManualClock::new(at(T0)))),
    )
    .await
    .expect("adopt");
    let manager = SchemaManager::new(&db);
    assert!(!manager.has_table(USERS).await.expect("catalog"));
    for column in [
        "username",
        "email",
        "password_hash",
        "status",
        "must_change_password",
        "session_version",
        "email_verified_at",
        "pending_email",
    ] {
        assert!(
            !manager
                .has_column(ACCOUNT_PROFILES_TABLE, column)
                .await
                .expect("catalog"),
            "{column} moved"
        );
    }
    for column in ["id", "role", "policy_group_id", "created_at", "updated_at"] {
        assert!(
            manager
                .has_column(ACCOUNT_PROFILES_TABLE, column)
                .await
                .expect("catalog"),
            "{column} kept"
        );
    }
    assert_eq!(
        scalar::<String>(
            &db,
            &format!("SELECT role FROM {ACCOUNT_PROFILES_TABLE} WHERE id = 1")
        )
        .await,
        Some("admin".to_owned())
    );
    keys_hold(&db).await;

    assert_eq!(
        import(Shape::Drive).reshape(&manager).await.expect("again"),
        ReshapeOutcome::AlreadyReshaped
    );
    assert_eq!(
        import(Shape::Drive).run(&manager).await.expect("again"),
        AccountImportOutcome::AlreadyMoved
    );
    close(database, db).await;
}

/// Every key around the profile table holds: to the account, from it, and the product's own.
async fn keys_hold(db: &DatabaseConnection) {
    let refused = async |sql: &str| db.execute_sql(sql).await.is_err();
    assert!(
        refused(&format!(
            "INSERT INTO {ACCOUNT_PROFILES_TABLE} (id, role, created_at, updated_at) \
             SELECT 99, role, created_at, updated_at FROM {ACCOUNT_PROFILES_TABLE} WHERE id = 1"
        ))
        .await,
        "a profile needs its account"
    );
    assert!(
        refused(&format!(
            "INSERT INTO {ACCOUNT_PROFILES_TABLE} (role, created_at, updated_at) \
             SELECT role, created_at, updated_at FROM {ACCOUNT_PROFILES_TABLE} WHERE id = 1"
        ))
        .await,
        "no id of its own: none is handed out that names an account"
    );
    assert!(
        !id_has_counter(db).await,
        "the profile's id has no counter of its own"
    );
    assert!(
        refused(&format!("DELETE FROM {TABLE} WHERE id = 2")).await,
        "an account with a profile is never deleted"
    );
    assert!(
        refused(&format!(
            "UPDATE {ACCOUNT_PROFILES_TABLE} SET policy_group_id = 9 WHERE id = 1"
        ))
        .await,
        "the profile's own key still holds"
    );
    assert!(
        refused("INSERT INTO files (id, owner_id) VALUES (11, 99)").await,
        "a file needs its owner's profile"
    );
    execute(
        db,
        &format!("DELETE FROM {ACCOUNT_PROFILES_TABLE} WHERE id = 1"),
    )
    .await;
    assert_eq!(
        scalar::<i64>(db, "SELECT COUNT(*) FROM files").await,
        Some(0),
        "the owner's files go with the profile"
    );
    assert_eq!(
        scalar::<Option<i64>>(db, "SELECT created_by FROM shares WHERE id = 20").await,
        Some(None),
        "the share stays, its creator cleared"
    );
}

/// Whether the profile table's `id` still draws its own values: a sequence or identity
/// (`PostgreSQL`), `AUTO_INCREMENT` (`MySQL`), `AUTOINCREMENT` (`SQLite`).
pub(super) async fn id_has_counter(db: &DatabaseConnection) -> bool {
    let sql = match db.get_database_backend() {
        DatabaseBackend::Postgres => format!(
            "SELECT CAST(COUNT(*) AS BIGINT) FROM pg_attribute \
             WHERE attrelid = to_regclass('{ACCOUNT_PROFILES_TABLE}') AND attname = 'id' \
             AND (attidentity <> '' OR pg_get_serial_sequence('{ACCOUNT_PROFILES_TABLE}', 'id') IS NOT NULL)"
        ),
        DatabaseBackend::MySql => format!(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{ACCOUNT_PROFILES_TABLE}' \
             AND COLUMN_NAME = 'id' AND EXTRA LIKE '%auto_increment%'"
        ),
        _ => format!(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' \
             AND name = '{ACCOUNT_PROFILES_TABLE}' AND upper(sql) LIKE '%AUTOINCREMENT%'"
        ),
    };
    scalar::<i64>(db, &sql).await.expect("catalog") > 0
}

/// Refused before any change: both tables present; a legacy row without an account; on
/// `SQLite`, foreign key enforcement on, and triggers on the legacy table; on `PostgreSQL`,
/// another column drawing from the id sequence.
pub(super) async fn a_reshape_refuses_what_it_cannot_carry(backend: Backend) {
    let (database, db) = open(backend, Shape::Drive).await;
    create_children(&db).await;
    seed_family(&db).await;
    let manager = SchemaManager::new(&db);
    import(Shape::Drive).run(&manager).await.expect("import");
    let reshape = async || import(Shape::Drive).reshape(&manager).await;

    seed(&db, Shape::Drive, &[Legacy::new(3, "carl")]).await;
    assert!(
        matches!(
            reshape().await,
            Err(AccountImportError::MissingAccounts { ids, .. }) if ids == [3]
        ),
        "a row added after the import"
    );
    execute(&db, &format!("DELETE FROM {USERS} WHERE id = 3")).await;

    execute(
        &db,
        &format!("CREATE TABLE {ACCOUNT_PROFILES_TABLE} (id BIGINT NOT NULL PRIMARY KEY)"),
    )
    .await;
    assert!(matches!(
        reshape().await,
        Err(AccountImportError::ProfilesTableExists { .. })
    ));
    execute(&db, &format!("DROP TABLE {ACCOUNT_PROFILES_TABLE}")).await;

    match db.get_database_backend() {
        DatabaseBackend::Sqlite => {
            // The test connection enforces foreign keys, as a product's runtime pool does.
            assert!(matches!(
                reshape().await,
                Err(AccountImportError::ForeignKeysOn)
            ));
            let one = independent_connections(&database, 1).await.remove(0);
            execute(&one, "PRAGMA foreign_keys = OFF").await;
            execute(
                &one,
                &format!(
                    "CREATE TRIGGER users_touch AFTER UPDATE ON {USERS} \
                     BEGIN SELECT 1; END"
                ),
            )
            .await;
            let triggered = import(Shape::Drive)
                .reshape(&SchemaManager::new(&one))
                .await;
            assert!(
                matches!(&triggered, Err(AccountImportError::TriggersOnUsers { triggers, .. }) if triggers == &["users_touch"]),
                "{triggered:?}"
            );
            one.close().await.expect("close");
        }
        DatabaseBackend::Postgres => {
            execute(
                &db,
                "CREATE TABLE borrowed (id BIGINT NOT NULL DEFAULT nextval('users_id_seq'))",
            )
            .await;
            let borrowed = reshape().await;
            assert!(
                matches!(&borrowed, Err(AccountImportError::SequenceInUse { columns, .. }) if columns == &["public.borrowed.id"]),
                "{borrowed:?}"
            );
        }
        _ => {}
    }
    assert!(
        manager
            .has_column(USERS, "password_hash")
            .await
            .expect("catalog"),
        "nothing changed"
    );
    close(database, db).await;
}

/// On `MySQL` the `MODIFY` runs with `foreign_key_checks` off; when it fails, the setting is on
/// again on the connection the pool gets back.
pub(super) async fn foreign_key_checks_come_back_after_a_failed_modify(backend: Backend) {
    let (database, db) = open(backend, Shape::Drive).await;
    if db.get_database_backend() != DatabaseBackend::MySql {
        close(database, db).await;
        return;
    }
    create_children(&db).await;
    seed_family(&db).await;
    import(Shape::Drive)
        .run(&SchemaManager::new(&db))
        .await
        .expect("import");
    let one = independent_connections(&database, 1).await.remove(0);
    let scenario = Scenario::new();
    let checks_off = scenario.arm("account_reshape.checks_off").expect("arm");
    let task_db = one.clone();
    let reshape = scenario.spawn("reshape", async move {
        import(Shape::Drive)
            .reshape(&SchemaManager::new(&task_db))
            .await
    });
    let paused = checks_off.reached().await.expect("checks are off");
    // The table goes away under it, so the `MODIFY` fails.
    execute(&db, &format!("RENAME TABLE {USERS} TO users_elsewhere")).await;
    drop(paused);
    assert!(matches!(
        reshape.join().await.expect("joined"),
        Err(AccountImportError::Database(_))
    ));
    checks_off.disarm();
    assert_eq!(
        scalar::<i64>(&one, "SELECT @@SESSION.foreign_key_checks").await,
        Some(1),
        "the setting is back"
    );
    one.close().await.expect("close");
    execute(&db, &format!("RENAME TABLE users_elsewhere TO {USERS}")).await;
    close(database, db).await;
}
