//! Adopting the Forge table: a product whose shipped migrations created the legacy unprefixed
//! `system_config` table (the shape `AsterDrive` and `AsterYggdrasil` ship) adds an import
//! migration, and `run_product_migrations` runs Forge first, then the product. Covered: a fresh
//! install, an upgrade with seeded rows (data equality), a rerun, pre-check failures that change
//! nothing, a legacy table whose keys collide byte for byte, the import outcomes, and two starters
//! at once.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_config::system::legacy;
use aster_forge_db::ExecuteSql as _;
use aster_forge_db_migration::legacy::{
    LegacyImport, LegacyImportError, LegacyImportOutcome, OversizedValue,
};
use aster_forge_db_migration::{
    FORGE_MIGRATION_TABLE, ForgeMigrationsError, run_product_migrations,
};
use chrono::{DateTime, TimeZone, Utc};
use sea_orm_migration::async_trait::async_trait;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};

use super::common::{lock, second_connection};
use super::{TABLE, has_table};
use aster_forge_test::database::TestDatabase;

#[path = "adoption/concurrent.rs"]
mod concurrent;

/// The legacy table the products' shipped migrations created.
const LEGACY: &str = "system_config";

/// The columns compared after an import, in both tables.
const COLUMNS: &[&str] = &[
    "id",
    "key",
    "value",
    "value_type",
    "requires_restart",
    "is_sensitive",
    "source",
    "visibility",
    "namespace",
    "category",
    "description",
    "updated_at",
    "updated_by",
];

/// One shipped product migration: a legacy table created with the frozen builders, the way
/// the products' own migrations create it.
struct LegacyTable {
    name: &'static str,
    create: fn(&SchemaManager<'_>) -> Vec<Statement>,
}

impl MigrationName for LegacyTable {
    fn name(&self) -> &str {
        self.name
    }
}

#[async_trait]
impl MigrationTrait for LegacyTable {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for statement in (self.create)(manager) {
            manager.get_connection().execute_raw(statement).await?;
        }
        Ok(())
    }
}

fn legacy_tables() -> Vec<Box<dyn MigrationTrait>> {
    fn build<S: sea_orm_migration::sea_orm::StatementBuilder>(
        manager: &SchemaManager<'_>,
        statement: &S,
    ) -> Statement {
        manager.get_database_backend().build(statement)
    }
    vec![Box::new(LegacyTable {
        name: "m20260101_000005_system_config",
        create: |manager| {
            vec![
                build(
                    manager,
                    &legacy::create_system_config_table(manager.get_database_backend()),
                ),
                build(manager, &legacy::create_system_config_key_unique_index()),
            ]
        },
    })]
}

/// A product without migrations, for creating only the Forge table.
struct NoLegacy;

impl MigratorTrait for NoLegacy {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// The product before it adopted the Forge table.
struct PreAdoption;

impl MigratorTrait for PreAdoption {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        legacy_tables()
    }
}

/// One adoption migration: imports (or discards) one legacy table.
struct Adopt {
    name: &'static str,
    import: fn() -> LegacyImport,
    discard: bool,
}

impl MigrationName for Adopt {
    fn name(&self) -> &str {
        self.name
    }
}

#[async_trait]
impl MigrationTrait for Adopt {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let import = (self.import)();
        if self.discard {
            import.discard(manager).await?;
        } else {
            import.run(manager).await?;
        }
        Ok(())
    }
}

/// The product after adoption: its shipped migrations, then one import migration per table.
struct Adopted;

impl MigratorTrait for Adopted {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        let mut migrations = legacy_tables();
        migrations.extend([Box::new(Adopt {
            name: "m20261202_000005_import_system_config",
            import: legacy::import,
            discard: false,
        }) as Box<dyn MigrationTrait>]);
        migrations
    }
}

async fn reset(db: &DatabaseConnection) {
    for table in [
        "system_config",
        "aster_forge_system_config",
        FORGE_MIGRATION_TABLE,
        "seaql_migrations",
    ] {
        db.execute_sql(&format!("DROP TABLE IF EXISTS {table}"))
            .await
            .expect("drop table");
    }
}

async fn count(db: &DatabaseConnection, table: &str) -> i64 {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT COUNT(*) FROM {table}"),
    ))
    .await
    .expect("count")
    .expect("row")
    .try_get_by_index::<i64>(0)
    .expect("count value")
}

async fn history(db: &DatabaseConnection, table: &str) -> Vec<String> {
    let mut names: Vec<String> = db
        .query_all_raw(Statement::from_string(
            db.get_database_backend(),
            format!("SELECT version FROM {table}"),
        ))
        .await
        .expect("history")
        .iter()
        .map(|row| row.try_get_by_index::<String>(0).expect("version"))
        .collect();
    names.sort();
    names
}

/// The config domain's set, the only Forge set this product extends.
fn config_set() -> aster_forge_db_migration::ForgeMigrations {
    aster_forge_db_migration::ForgeMigrations::new()
        .extend(aster_forge_config::system::migrations())
}

/// The recorded names of the config entries.
fn forge_entry_names() -> Vec<String> {
    vec![
        "com.astercosm.forge.config/m20261204_000001_system_config".to_owned(),
        "com.astercosm.forge.config/m20261223_000001_system_config_lock".to_owned(),
    ]
}

fn names<M: MigratorTrait>() -> Vec<String> {
    let mut names: Vec<String> = M::migrations()
        .iter()
        .map(|migration| migration.name().to_owned())
        .collect();
    names.sort();
    names
}

/// Every row of `table` as text, ordered by `key`, for exact comparisons.
async fn rows(
    db: &DatabaseConnection,
    table: &str,
    columns: &[&str],
    key: &str,
) -> Vec<Vec<Option<String>>> {
    let backend = db.get_database_backend();
    let (quote, text) = match backend {
        DatabaseBackend::MySql => ('`', "CHAR"),
        _ => ('"', "TEXT"),
    };
    let select = columns
        .iter()
        .map(|column| format!("CAST({quote}{column}{quote} AS {text})"))
        .collect::<Vec<_>>()
        .join(", ");
    db.query_all_raw(Statement::from_string(
        backend,
        format!("SELECT {select} FROM {table} ORDER BY {quote}{key}{quote}"),
    ))
    .await
    .expect("rows")
    .iter()
    .map(|row| {
        (0..columns.len())
            .map(|index| row.try_get_by_index::<Option<String>>(index).expect("text"))
            .collect()
    })
    .collect()
}

fn at(seconds: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_780_000_000 + seconds, 123_000)
        .single()
        .expect("timestamp")
}

/// Builds a multi-row insert.
fn insert(
    backend: DatabaseBackend,
    table: &str,
    columns: &[&str],
    rows: Vec<Vec<SimpleExpr>>,
) -> Statement {
    let mut statement = Query::insert();
    statement
        .into_table(Alias::new(table))
        .columns(columns.iter().map(|column| Alias::new(*column)));
    for row in rows {
        statement.values_panic(row);
    }
    backend.build(&statement)
}

/// Seeds the legacy table with rows covering nulls, defaults and explicit ids.
async fn seed_legacy(db: &DatabaseConnection) {
    let statement = insert(
        db.get_database_backend(),
        LEGACY,
        COLUMNS,
        vec![
            vec![
                5_i64.into(),
                "site_name".into(),
                "Aster".into(),
                "string".into(),
                false.into(),
                false.into(),
                "system".into(),
                "public".into(),
                "".into(),
                "general".into(),
                "Site name".into(),
                at(0).into(),
                Option::<i64>::None.into(),
            ],
            vec![
                6_i64.into(),
                "smtp_password".into(),
                "secret".into(),
                "string".into(),
                true.into(),
                true.into(),
                "custom".into(),
                "private".into(),
                "mail".into(),
                "mail".into(),
                "SMTP password".into(),
                at(9).into(),
                Some(1_i64).into(),
            ],
        ],
    );
    db.execute_raw(statement).await.expect("seed legacy rows");
}

async fn legacy_snapshot(db: &DatabaseConnection) -> Vec<Vec<Option<String>>> {
    rows(db, LEGACY, COLUMNS, "id").await
}

async fn forge_snapshot(db: &DatabaseConnection) -> Vec<Vec<Option<String>>> {
    rows(db, TABLE, COLUMNS, "id").await
}

/// A new database: the legacy migration creates an empty table, the import moves nothing and
/// drops it, and only the Forge table remains.
async fn fresh_install(db: &DatabaseConnection) {
    reset(db).await;
    run_product_migrations::<Adopted>(
        db,
        config_set(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("fresh install");
    assert!(!has_table(db, LEGACY).await);
    assert!(has_table(db, TABLE).await);
    assert_eq!(
        history(db, FORGE_MIGRATION_TABLE).await,
        forge_entry_names()
    );
    assert_eq!(history(db, "seaql_migrations").await, names::<Adopted>());
}

/// A database at the product's pre-adoption migrations, with rows: the import moves every row
/// unchanged and drops the legacy table. A rerun changes nothing.
async fn upgrade_then_rerun(db: &DatabaseConnection) {
    reset(db).await;
    #[expect(
        clippy::disallowed_methods,
        reason = "seeds the pre-adoption product schema, which predates the Forge migrations"
    )]
    PreAdoption::up(db, None)
        .await
        .expect("pre-adoption schema");
    seed_legacy(db).await;
    let before = legacy_snapshot(db).await;
    run_product_migrations::<Adopted>(
        db,
        config_set(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("adopt");
    assert_eq!(
        forge_snapshot(db).await,
        before,
        "every row moved unchanged"
    );
    assert!(!has_table(db, LEGACY).await);

    let after = forge_snapshot(db).await;
    run_product_migrations::<Adopted>(
        db,
        config_set(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("rerun");
    assert_eq!(forge_snapshot(db).await, after, "a rerun changes nothing");
    assert_eq!(history(db, "seaql_migrations").await, names::<Adopted>());
}

/// A check that fails before the failing import changes anything: a legacy row colliding on a
/// unique key with a different Forge row. The failing import keeps its source table and rows.
/// Fixing the cause and rerunning adopts. (The unexpected-column checks run on the audit table
/// in `aster_forge_audit`.)
async fn precheck_failures_change_nothing(db: &DatabaseConnection) {
    reset(db).await;
    #[expect(
        clippy::disallowed_methods,
        reason = "seeds the pre-adoption product schema, which predates the Forge migrations"
    )]
    PreAdoption::up(db, None)
        .await
        .expect("pre-adoption schema");
    seed_legacy(db).await;
    // A different Forge row already holds a legacy row's unique key.
    if !has_table(db, "aster_forge_system_config").await {
        run_product_migrations::<PreAdoption>(
            db,
            config_set(),
            &lock(),
            aster_forge_db::clock::Clock::new(std::sync::Arc::new(
                aster_forge_utils::time::SystemClock,
            )),
        )
        .await
        .expect("forge tables");
    }
    db.execute_sql(
        "INSERT INTO aster_forge_system_config (id, \"key\", value, value_type, requires_restart, \
         is_sensitive, source, visibility, namespace, category, description, updated_at) \
         VALUES (900, 'site_name', 'Other', 'string', false, false, 'system', 'public', '', \
         'general', 'x', '2026-01-01 00:00:00')"
            .replace(
                '"',
                if db.get_database_backend() == DatabaseBackend::MySql {
                    "`"
                } else {
                    "\""
                },
            )
            .as_str(),
    )
    .await
    .expect("conflicting Forge row");
    let config_before = rows(db, "system_config", COLUMNS, "id").await;
    let error = run_product_migrations::<Adopted>(
        db,
        config_set(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect_err("unique conflict");
    // The import's refusal is the migration's own message: the operator reads it through
    // `operator_detail`, and the error's `Display` and `Debug` leave it out.
    assert!(
        matches!(&error, ForgeMigrationsError::ProductMigrations(_)),
        "{error:?}"
    );
    let detail = error.operator_detail().to_string();
    assert!(detail.contains("collide"), "{detail}");
    assert!(
        !format!("{error} {error:?}").contains("collide"),
        "{error:?}"
    );
    assert_eq!(
        rows(db, "system_config", COLUMNS, "id").await,
        config_before
    );
    assert!(has_table(db, "system_config").await, "the source is kept");
    assert_eq!(count(db, "aster_forge_system_config").await, 1);
    db.execute_sql("DELETE FROM aster_forge_system_config WHERE id = 900")
        .await
        .expect("remove conflict");
    run_product_migrations::<Adopted>(
        db,
        config_set(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("adopt after fixing the causes");
    assert!(!has_table(db, "system_config").await);
    assert_eq!(count(db, "aster_forge_system_config").await, 2);
}

/// A legacy table whose keys collide once compared byte for byte (here it lost its unique index,
/// so two rows share a key) is refused before anything changes, listing every duplicated key:
/// the Forge key is byte-exact and unique. Keys differing only in case are not duplicates.
async fn byte_duplicate_keys_are_refused(db: &DatabaseConnection) {
    reset(db).await;
    #[expect(
        clippy::disallowed_methods,
        reason = "seeds the pre-adoption product schema, which predates the Forge migrations"
    )]
    PreAdoption::up(db, None)
        .await
        .expect("pre-adoption schema");
    run_product_migrations::<PreAdoption>(
        db,
        config_set(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("forge tables");
    let backend = db.get_database_backend();
    let index = legacy::SYSTEM_CONFIG_KEY_UNIQUE_INDEX;
    db.execute_sql(&if backend == DatabaseBackend::MySql {
        format!("DROP INDEX {index} ON {LEGACY}")
    } else {
        format!("DROP INDEX {index}")
    })
    .await
    .expect("drop the legacy unique index");
    let row = |id: i64, key: &str| -> Vec<SimpleExpr> {
        vec![
            id.into(),
            key.into(),
            "value".into(),
            "string".into(),
            false.into(),
            false.into(),
            "custom".into(),
            "private".into(),
            "".into(),
            "".into(),
            "".into(),
            at(0).into(),
            Option::<i64>::None.into(),
        ]
    };
    db.execute_raw(insert(
        backend,
        LEGACY,
        COLUMNS,
        vec![
            row(1, "twice"),
            row(2, "twice"),
            row(3, "Dup"),
            row(4, "dup"),
            row(5, "dup"),
            row(6, "single"),
        ],
    ))
    .await
    .expect("legacy rows");
    let before = legacy_snapshot(db).await;
    let error = legacy::import()
        .run(&SchemaManager::new(db))
        .await
        .expect_err("duplicate keys");
    let LegacyImportError::DuplicateKeys {
        legacy_table,
        key,
        values,
    } = &error
    else {
        panic!("expected duplicate keys, got {error:?}");
    };
    assert_eq!(legacy_table, LEGACY);
    assert_eq!(key, &["key"]);
    assert_eq!(values, &[vec!["dup".to_owned()], vec!["twice".to_owned()]]);
    assert_eq!(legacy_snapshot(db).await, before, "nothing changed");
    assert_eq!(count(db, TABLE).await, 0);
}

/// On `SQLite` a legacy key column may declare `COLLATE NOCASE`: keys differing only in case are
/// still distinct byte for byte, so they import as two rows instead of being refused as
/// duplicates (the duplicate check groups with `COLLATE BINARY`).
async fn nocase_legacy_keys_import_as_distinct_rows(db: &DatabaseConnection) {
    if db.get_database_backend() != DatabaseBackend::Sqlite {
        return;
    }
    reset(db).await;
    run_product_migrations::<NoLegacy>(
        db,
        config_set(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("forge tables");
    let create = db
        .get_database_backend()
        .build(&legacy::create_system_config_table(DatabaseBackend::Sqlite))
        .to_string()
        .replace(
            "\"key\" varchar(128)",
            "\"key\" varchar(128) COLLATE NOCASE",
        );
    assert!(create.contains("COLLATE NOCASE"), "{create}");
    db.execute_sql(&create).await.expect("nocase legacy table");
    let row = |id: i64, key: &str| -> Vec<SimpleExpr> {
        vec![
            id.into(),
            key.into(),
            key.into(),
            "string".into(),
            false.into(),
            false.into(),
            "custom".into(),
            "private".into(),
            "".into(),
            "".into(),
            "".into(),
            at(0).into(),
            Option::<i64>::None.into(),
        ]
    };
    db.execute_raw(insert(
        DatabaseBackend::Sqlite,
        LEGACY,
        COLUMNS,
        vec![row(1, "SITE_NAME"), row(2, "site_name")],
    ))
    .await
    .expect("legacy rows");
    assert_eq!(
        legacy::import()
            .run(&SchemaManager::new(db))
            .await
            .expect("distinct keys import"),
        LegacyImportOutcome::Imported {
            inserted: 2,
            already_present: 0,
        }
    );
    assert_eq!(count(db, TABLE).await, 2);
}

/// The import outcomes, called directly: an import pointed at another source table that does not
/// exist finds nothing. (Discarding runs on the runtime lease table in `aster_forge_runtime`; the
/// interrupted-copy and same-table cases on the audit table in `aster_forge_audit`.)
async fn import_outcomes(db: &DatabaseConnection) {
    reset(db).await;
    #[expect(
        clippy::disallowed_methods,
        reason = "seeds the pre-adoption product schema, which predates the Forge migrations"
    )]
    PreAdoption::up(db, None)
        .await
        .expect("pre-adoption schema");
    seed_legacy(db).await;
    run_product_migrations::<PreAdoption>(
        db,
        config_set(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("forge tables");
    let manager = SchemaManager::new(db);
    let renamed = legacy::import().from_table("product_settings");
    assert_eq!(renamed.source(), "product_settings");
    assert_eq!(renamed.target(), "aster_forge_system_config");
    assert_eq!(
        renamed.run(&manager).await.expect("no such table"),
        LegacyImportOutcome::NoLegacyTable
    );
}

/// A legacy value longer than the Forge table stores (a `PostgreSQL` or `SQLite` `text` holds
/// more than `SYSTEM_CONFIG_VALUE_MAX_BYTES`; a `MySQL` one does not) fails the import before
/// anything changes, naming each key, its length and the limit, and telling the operator to
/// shorten it. Shortened, the import adopts it.
async fn oversized_legacy_values_are_refused(db: &DatabaseConnection) {
    let backend = db.get_database_backend();
    if backend == DatabaseBackend::MySql {
        return;
    }
    reset(db).await;
    #[expect(
        clippy::disallowed_methods,
        reason = "seeds the pre-adoption product schema, which predates the Forge migrations"
    )]
    PreAdoption::up(db, None)
        .await
        .expect("pre-adoption schema");
    run_product_migrations::<PreAdoption>(
        db,
        config_set(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("forge tables");
    seed_legacy(db).await;
    db.execute_sql(&format!(
        "UPDATE {LEGACY} SET value = '{}' WHERE \"key\" = 'smtp_password'",
        "v".repeat(70_000)
    ))
    .await
    .expect("an oversized legacy value");
    let before = legacy_snapshot(db).await;
    let error = legacy::import()
        .run(&SchemaManager::new(db))
        .await
        .expect_err("an oversized value");
    let LegacyImportError::TooLong {
        column,
        max_bytes,
        values,
        ..
    } = &error
    else {
        panic!("expected an oversized value, got {error:?}");
    };
    assert_eq!((*column, *max_bytes), ("value", 65_535));
    assert_eq!(
        values,
        &[OversizedValue {
            row: "smtp_password".to_owned(),
            bytes: 70_000
        }]
    );
    let message = error.to_string();
    assert_eq!(
        message,
        "system_config.value holds values longer than the 65535 bytes aster_forge_system_config \
         stores (key 'smtp_password' is 70000 bytes); shorten them in system_config and run the \
         migration again"
    );
    assert!(
        !message.contains("vvvv"),
        "the value never reaches the message"
    );
    assert_eq!(legacy_snapshot(db).await, before, "nothing changed");
    assert_eq!(count(db, TABLE).await, 0);
    db.execute_sql(&format!(
        "UPDATE {LEGACY} SET value = 'short' WHERE \"key\" = 'smtp_password'"
    ))
    .await
    .expect("shorten");
    legacy::import()
        .run(&SchemaManager::new(db))
        .await
        .expect("adopted once shortened");
    assert_eq!(count(db, TABLE).await, 2);
}

/// Every adoption scenario on `db`, then two starters at once on two more connections to
/// `database`.
pub(super) async fn adoption(database: &TestDatabase, db: &DatabaseConnection) {
    fresh_install(db).await;
    upgrade_then_rerun(db).await;
    precheck_failures_change_nothing(db).await;
    import_outcomes(db).await;
    byte_duplicate_keys_are_refused(db).await;
    oversized_legacy_values_are_refused(db).await;
    nocase_legacy_keys_import_as_distinct_rows(db).await;
    let second = second_connection(database).await;
    let impatient = second_connection(database).await;
    if db.get_database_backend() == DatabaseBackend::Sqlite {
        impatient
            .execute_sql("PRAGMA busy_timeout = 50")
            .await
            .expect("short busy timeout");
    }
    concurrent::concurrent_starts(db, &second, &impatient).await;
    impatient.close().await.expect("close");
    second.close().await.expect("close");
    reset(db).await;
}
