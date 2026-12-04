//! Adopting the Forge tables, on every backend: a product whose shipped migrations created the
//! legacy unprefixed tables (the shapes `AsterDrive` and `AsterYggdrasil` ship) adds import
//! migrations, and [`run_product_migrations`] runs Forge first, then the product. Covered: a
//! fresh install, an upgrade with seeded rows (data equality), a rerun, pre-check failures that
//! change nothing, the import outcomes, derived columns, and two starters at once. The audit table's adoption is
//! tested in `aster_forge_audit`, which owns it. `SQLite` always runs;
//! `PostgreSQL` and `MySQL` use the shared test services (`MySQL` runs in CI).

mod common;

use aster_forge_db_migration::legacy::{
    self, DerivedColumn, DerivedValue, LegacyImport, LegacyImportError, LegacyImportOutcome,
};
use aster_forge_db_migration::{
    FORGE_MIGRATION_TABLE, ForgeMigrationsError, MigrationLockOptions, run_product_migrations,
};
use chrono::{DateTime, TimeZone, Utc};
use common::TestDatabase;
use sea_orm_migration::async_trait::async_trait;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{
    ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, QueryResult, Statement,
};

/// A legacy table, its Forge table, and the columns compared after an import.
struct Moved {
    legacy: &'static str,
    forge: &'static str,
    columns: &'static [&'static str],
    key: &'static str,
}

const MOVED: [Moved; 1] = [Moved {
    legacy: "system_config",
    forge: "aster_forge_system_config",
    columns: &[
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
    ],
    key: "id",
}];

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

/// The product before it adopted the Forge tables.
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

/// A pause inside the migration lock, for [`concurrent_starts`]: the starter that applies
/// [`GateMigration`] stops there, holding the lock, until the test releases it.
struct Gate {
    entered: std::sync::atomic::AtomicUsize,
    inside: tokio::sync::Notify,
    /// Set once; releases every starter waiting in the gate, however many entered it.
    release: tokio::sync::watch::Sender<bool>,
}

impl Gate {
    fn new() -> Self {
        Self {
            entered: std::sync::atomic::AtomicUsize::new(0),
            inside: tokio::sync::Notify::new(),
            release: tokio::sync::watch::Sender::new(false),
        }
    }
}

static GATE: std::sync::Mutex<Option<std::sync::Arc<Gate>>> = std::sync::Mutex::new(None);
/// The backends' adoption tests run in parallel; one gate is armed at a time.
static GATE_USER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct GateMigration;

impl MigrationName for GateMigration {
    fn name(&self) -> &'static str {
        "m20261202_000099_gate"
    }
}

#[async_trait]
impl MigrationTrait for GateMigration {
    async fn up(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        let gate = GATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(gate) = gate {
            gate.entered
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            gate.inside.notify_one();
            let mut released = gate.release.subscribe();
            released
                .wait_for(|released| *released)
                .await
                .map_err(|error| DbErr::Custom(format!("gate dropped: {error}")))?;
        }
        Ok(())
    }
}

/// [`Adopted`] plus [`GateMigration`] last.
struct Gated;

impl MigratorTrait for Gated {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        let mut migrations = Adopted::migrations();
        migrations.push(Box::new(GateMigration));
        migrations
    }
}

/// The product after adoption: its shipped migrations, then one import migration per table.
struct Adopted;

impl MigratorTrait for Adopted {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        let mut migrations = legacy_tables();
        migrations.extend([Box::new(Adopt {
            name: "m20261202_000005_import_system_config",
            import: LegacyImport::system_config,
            discard: false,
        }) as Box<dyn MigrationTrait>]);
        migrations
    }
}

fn lock() -> MigrationLockOptions {
    MigrationLockOptions::new("aster-forge-db-migration-adoption-test")
}

async fn reset(db: &DatabaseConnection) {
    for table in [
        "system_config",
        "aster_forge_system_config",
        FORGE_MIGRATION_TABLE,
        "seaql_migrations",
    ] {
        db.execute_unprepared(&format!("DROP TABLE IF EXISTS {table}"))
            .await
            .expect("drop table");
    }
}

async fn has_table(db: &DatabaseConnection, table: &str) -> bool {
    SchemaManager::new(db)
        .has_table(table)
        .await
        .expect("table check")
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

/// Every Forge migration set (the test runs with every table feature).
fn every_forge_set() -> aster_forge_db_migration::ForgeMigrations {
    aster_forge_db_migration::ForgeMigrations::new()
        .extend(aster_forge_db_migration::system_config_migrations())
}

/// The recorded names of every Forge entry, sorted.
fn forge_entry_names() -> Vec<String> {
    let mut names: Vec<String> = ["com.astercosm.forge.config/m20261202_000104_system_config"]
        .map(str::to_owned)
        .into();
    names.sort();
    names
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

/// Seeds every legacy table with rows covering nulls, defaults and explicit ids.
async fn seed_legacy(db: &DatabaseConnection) {
    let backend = db.get_database_backend();
    for statement in [seed_system_config(backend)] {
        db.execute_raw(statement).await.expect("seed legacy row");
    }
}

fn seed_system_config(backend: DatabaseBackend) -> Statement {
    insert(
        backend,
        "system_config",
        MOVED[0].columns,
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
    )
}

async fn legacy_snapshot(db: &DatabaseConnection) -> Vec<Vec<Vec<Option<String>>>> {
    let mut snapshot = Vec::new();
    for moved in &MOVED {
        snapshot.push(rows(db, moved.legacy, moved.columns, moved.key).await);
    }
    snapshot
}

async fn forge_snapshot(db: &DatabaseConnection) -> Vec<Vec<Vec<Option<String>>>> {
    let mut snapshot = Vec::new();
    for moved in &MOVED {
        snapshot.push(rows(db, moved.forge, moved.columns, moved.key).await);
    }
    snapshot
}

/// A new database: the legacy migrations create empty tables, the imports move nothing and
/// drop them, and only the Forge tables remain.
async fn fresh_install(db: &DatabaseConnection) {
    reset(db).await;
    run_product_migrations::<Adopted>(db, every_forge_set(), &lock())
        .await
        .expect("fresh install");
    for moved in &MOVED {
        assert!(!has_table(db, moved.legacy).await, "{}", moved.legacy);
        assert!(has_table(db, moved.forge).await, "{}", moved.forge);
    }
    assert_eq!(
        history(db, FORGE_MIGRATION_TABLE).await,
        forge_entry_names()
    );
    assert_eq!(history(db, "seaql_migrations").await, names::<Adopted>());
}

/// A database at the product's pre-adoption migrations, with rows: the import moves every row
/// unchanged, drops the legacy tables, and the stores carry on. A rerun changes nothing.
async fn upgrade_then_rerun(db: &DatabaseConnection) {
    reset(db).await;
    PreAdoption::up(db, None)
        .await
        .expect("pre-adoption schema");
    seed_legacy(db).await;
    let before = legacy_snapshot(db).await;
    run_product_migrations::<Adopted>(db, every_forge_set(), &lock())
        .await
        .expect("adopt");
    assert_eq!(
        forge_snapshot(db).await,
        before,
        "every row moved unchanged"
    );
    for moved in &MOVED {
        assert!(!has_table(db, moved.legacy).await, "{}", moved.legacy);
    }

    let after = forge_snapshot(db).await;
    run_product_migrations::<Adopted>(db, every_forge_set(), &lock())
        .await
        .expect("rerun");
    assert_eq!(forge_snapshot(db).await, after, "a rerun changes nothing");
    assert_eq!(history(db, "seaql_migrations").await, names::<Adopted>());
}

/// A check that fails before the failing import changes anything: a legacy row colliding on a
/// unique key with a different Forge row. The failing import keeps its source table and rows.
/// Fixing the cause and rerunning adopts. (Imports of other tables that finished before a
/// failing one stay done only where the backend committed them; that ordering is covered by the
/// domain crates' adoption tests.) (The unexpected-column checks run on the audit table in
/// `aster_forge_audit`.)
async fn precheck_failures_change_nothing(db: &DatabaseConnection) {
    reset(db).await;
    PreAdoption::up(db, None)
        .await
        .expect("pre-adoption schema");
    seed_legacy(db).await;
    // A different Forge row already holds a legacy row's unique key.
    if !has_table(db, "aster_forge_system_config").await {
        run_product_migrations::<PreAdoption>(db, every_forge_set(), &lock())
            .await
            .expect("forge tables");
    }
    db.execute_unprepared(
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
    let config_before = rows(db, "system_config", MOVED[0].columns, "id").await;
    let error = run_product_migrations::<Adopted>(db, every_forge_set(), &lock())
        .await
        .expect_err("unique conflict");
    assert!(error.to_string().contains("collide"), "{error}");
    assert_eq!(
        rows(db, "system_config", MOVED[0].columns, "id").await,
        config_before
    );
    assert!(has_table(db, "system_config").await, "the source is kept");
    assert_eq!(count(db, "aster_forge_system_config").await, 1);
    db.execute_unprepared("DELETE FROM aster_forge_system_config WHERE id = 900")
        .await
        .expect("remove conflict");
    run_product_migrations::<Adopted>(db, every_forge_set(), &lock())
        .await
        .expect("adopt after fixing the causes");
    assert!(!has_table(db, "system_config").await);
    assert_eq!(count(db, "aster_forge_system_config").await, 2);
}

/// The import outcomes, called directly: an import pointed at another source table that does not
/// exist finds nothing. (Discarding runs on the runtime lease table in `aster_forge_runtime`; the
/// interrupted-copy and same-table cases on the audit table in `aster_forge_audit`.)
async fn import_outcomes(db: &DatabaseConnection) {
    reset(db).await;
    PreAdoption::up(db, None)
        .await
        .expect("pre-adoption schema");
    seed_legacy(db).await;
    run_product_migrations::<PreAdoption>(db, every_forge_set(), &lock())
        .await
        .expect("forge tables");
    let manager = SchemaManager::new(db);
    let renamed = LegacyImport::system_config().from_table("product_settings");
    assert_eq!(renamed.source(), "product_settings");
    assert_eq!(renamed.target(), "aster_forge_system_config");
    assert_eq!(
        renamed.run(&manager).await.expect("no such table"),
        LegacyImportOutcome::NoLegacyTable
    );
}

/// A legacy `things` table and its Forge table, which has two columns legacy rows lack.
const THINGS: &str = "legacy_things";
const FORGE_THINGS: &str = "aster_forge_things";

/// The computed column: the name's bytes padded to 32 (the column width, so every backend reads
/// back the same bytes). The name `refused` makes the computation fail.
fn name_digest(row: &QueryResult) -> Result<Vec<u8>, DbErr> {
    let name: String = row.try_get("", "name")?;
    if name == "refused" {
        return Err(DbErr::Custom("refused by the computation".to_owned()));
    }
    let mut bytes = name.into_bytes();
    bytes.resize(32, b'.');
    Ok(bytes)
}

fn things_import() -> LegacyImport {
    LegacyImport::new(THINGS, FORGE_THINGS, &["id", "name"], &["id"])
        .unique_keys(&[&["thing_key"]])
        .derived_columns(&[
            DerivedColumn {
                column: "thing_key",
                value: DerivedValue::PrefixedText {
                    prefix: "legacy:",
                    from: "id",
                },
            },
            DerivedColumn {
                column: "digest",
                value: DerivedValue::ComputedBytes {
                    from: &["name"],
                    compute: name_digest,
                },
            },
        ])
}

async fn create_things(db: &DatabaseConnection) {
    let manager = SchemaManager::new(db);
    for table in [THINGS, FORGE_THINGS] {
        db.execute_unprepared(&format!("DROP TABLE IF EXISTS {table}"))
            .await
            .expect("drop");
    }
    manager
        .create_table(
            Table::create()
                .table(Alias::new(THINGS))
                .col(
                    ColumnDef::new(Alias::new("id"))
                        .big_integer()
                        .not_null()
                        .primary_key(),
                )
                .col(ColumnDef::new(Alias::new("name")).string_len(64).not_null())
                .to_owned(),
        )
        .await
        .expect("legacy things");
    manager
        .create_table(
            Table::create()
                .table(Alias::new(FORGE_THINGS))
                .col(
                    ColumnDef::new(Alias::new("id"))
                        .big_integer()
                        .not_null()
                        .primary_key(),
                )
                .col(ColumnDef::new(Alias::new("name")).string_len(64).not_null())
                .col(
                    ColumnDef::new(Alias::new("thing_key"))
                        .string_len(64)
                        .not_null()
                        .unique_key(),
                )
                .col(
                    ColumnDef::new(Alias::new("digest"))
                        .binary_len(32)
                        .not_null(),
                )
                .to_owned(),
        )
        .await
        .expect("forge things");
    for (id, name) in [(1, "one"), (2, "two")] {
        db.execute(
            Query::insert()
                .into_table(Alias::new(THINGS))
                .columns([Alias::new("id"), Alias::new("name")])
                .values_panic([i64::from(id).into(), name.into()]),
        )
        .await
        .expect("seed legacy thing");
    }
}

/// The columns of `table`, as the import reads them.
async fn column_names(db: &DatabaseConnection, table: &str) -> Vec<String> {
    let manager = SchemaManager::new(db);
    let mut names = Vec::new();
    for column in ["id", "name", "thing_key", "digest"] {
        if manager
            .has_column(table, column)
            .await
            .expect("column check")
        {
            names.push(column.to_owned());
        }
    }
    names
}

async fn digests(db: &DatabaseConnection) -> Vec<(i64, Vec<u8>)> {
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT id, digest FROM {FORGE_THINGS} ORDER BY id"),
    ))
    .await
    .expect("digests")
    .iter()
    .map(|row| {
        (
            row.try_get_by_index::<i64>(0).expect("id"),
            row.try_get_by_index::<Vec<u8>>(1).expect("digest"),
        )
    })
    .collect()
}

/// A Forge row written directly, as a product or an earlier interrupted import left it.
async fn insert_forge_thing(db: &DatabaseConnection, id: i64, name: &str, key: &str) {
    db.execute(
        Query::insert()
            .into_table(Alias::new(FORGE_THINGS))
            .columns(["id", "name", "thing_key", "digest"].map(Alias::new))
            .values_panic([id.into(), name.into(), key.into(), padded(name).into()]),
    )
    .await
    .expect("forge row");
}

fn padded(name: &str) -> Vec<u8> {
    let mut bytes = name.as_bytes().to_vec();
    bytes.resize(32, b'.');
    bytes
}

/// The last step of [`derived_columns`]: more legacy rows than one computation batch reads,
/// next to row 1 already imported, so the computed values span batches.
async fn imports_across_compute_batches(db: &DatabaseConnection) {
    let manager = SchemaManager::new(db);
    let mut more = Query::insert();
    more.into_table(Alias::new(THINGS))
        .columns([Alias::new("id"), Alias::new("name")]);
    for id in 3..=1203_i64 {
        more.values_panic([id.into(), format!("n{id}").into()]);
    }
    db.execute(&more).await.expect("more legacy things");
    assert_eq!(
        things_import().run(&manager).await.expect("import"),
        LegacyImportOutcome::Imported {
            inserted: 1202,
            already_present: 1
        }
    );
    assert!(!has_table(db, THINGS).await);
    let expected: Vec<Vec<Option<String>>> = (1..=1203_i64)
        .map(|id| {
            let name = match id {
                1 => "one".to_owned(),
                2 => "two".to_owned(),
                _ => format!("n{id}"),
            };
            vec![
                Some(id.to_string()),
                Some(name),
                Some(format!("legacy:{id}")),
            ]
        })
        .collect();
    // `rows` orders by the text form on PostgreSQL; compare in id order.
    let mut imported = rows(db, FORGE_THINGS, &["id", "name", "thing_key"], "id").await;
    imported.sort_by_key(|row| row[0].as_deref().and_then(|id| id.parse::<i64>().ok()));
    assert_eq!(imported, expected);
    assert_eq!(
        digests(db).await,
        expected
            .iter()
            .map(|row| {
                let id = row[0]
                    .as_deref()
                    .and_then(|id| id.parse().ok())
                    .expect("id");
                (id, padded(row[1].as_deref().expect("name")))
            })
            .collect::<Vec<_>>()
    );
}

/// Derived columns: every check runs before any write and the legacy table is never altered. A
/// derived key taken by another Forge row and a failing computation both refuse with nothing
/// changed; once fixed, the copy fills the derived key in SQL and the computed bytes in its
/// transaction, and a rerun after an interrupted drop finds the rows present.
async fn derived_columns(db: &DatabaseConnection) {
    create_things(db).await;
    let manager = SchemaManager::new(db);
    let legacy_before = rows(db, THINGS, &["id", "name"], "id").await;
    // A Forge row already holds the key the legacy row 2 derives.
    insert_forge_thing(db, 90, "product", "legacy:2").await;
    let error = things_import()
        .run(&manager)
        .await
        .expect_err("the taken derived key");
    assert!(
        matches!(
            &error,
            LegacyImportError::Conflicts { key, rows: 1, .. } if key == &["thing_key".to_owned()]
        ),
        "{error:?}"
    );
    assert_eq!(rows(db, THINGS, &["id", "name"], "id").await, legacy_before);
    assert_eq!(column_names(db, THINGS).await, ["id", "name"]);
    assert_eq!(count(db, FORGE_THINGS).await, 1);
    db.execute_unprepared(&format!("DELETE FROM {FORGE_THINGS}"))
        .await
        .expect("remove the product row");
    // A computation that fails refuses inside the copy transaction, before the insert.
    db.execute_unprepared(&format!(
        "UPDATE {THINGS} SET name = 'refused' WHERE id = 2"
    ))
    .await
    .expect("a row the computation refuses");
    let error = things_import()
        .run(&manager)
        .await
        .expect_err("the computation fails");
    assert!(
        matches!(
            &error,
            LegacyImportError::Database(DbErr::Custom(message))
                if message == "refused by the computation"
        ),
        "{error:?}"
    );
    assert_eq!(count(db, FORGE_THINGS).await, 0);
    assert_eq!(count(db, THINGS).await, 2);
    assert_eq!(column_names(db, THINGS).await, ["id", "name"]);
    db.execute_unprepared(&format!("UPDATE {THINGS} SET name = 'two' WHERE id = 2"))
        .await
        .expect("restore");
    // A Forge row with a legacy row's id but another derived key is not that row imported.
    insert_forge_thing(db, 1, "one", "product:1").await;
    let error = things_import()
        .run(&manager)
        .await
        .expect_err("same id, other derived key");
    assert!(
        matches!(
            &error,
            LegacyImportError::Conflicts { key, rows: 1, .. } if key == &["id".to_owned()]
        ),
        "{error:?}"
    );
    db.execute_unprepared(&format!("DELETE FROM {FORGE_THINGS}"))
        .await
        .expect("remove it");
    // An interrupted earlier run: row 1 was copied, with its derived values, but the drop
    // didn't happen.
    insert_forge_thing(db, 1, "one", "legacy:1").await;
    imports_across_compute_batches(db).await;
    db.execute_unprepared(&format!("DROP TABLE {FORGE_THINGS}"))
        .await
        .expect("drop");
}

/// Waits until a second session is observed waiting for the migration lock that the first
/// starter holds: on `PostgreSQL` a session that ran `pg_try_advisory_lock` after `since` (a
/// server timestamp) without holding an advisory lock; on `MySQL` a pending `GET_LOCK` on the
/// namespace. `SQLite` has no observable lock wait (the second starter blocks in
/// `BEGIN IMMEDIATE`), so there it only checks that the second starter has not finished after a
/// bounded window; the gate count below still fails if the lock lets it through.
async fn wait_until_contending(
    db: &DatabaseConnection,
    lock: &MigrationLockOptions,
    since: &str,
    second: &tokio::task::JoinHandle<
        Result<aster_forge_db::schema::ForgeReady, ForgeMigrationsError>,
    >,
) {
    let backend = db.get_database_backend();
    let probe = match backend {
        DatabaseBackend::Postgres => Statement::from_sql_and_values(
            backend,
            "SELECT CAST(COUNT(*) AS BIGINT) FROM pg_stat_activity a \
             WHERE a.datname = current_database() AND a.pid <> pg_backend_pid() \
             AND a.query LIKE 'SELECT pg_try_advisory_lock%' \
             AND a.state_change > CAST($1 AS timestamptz) \
             AND NOT EXISTS (SELECT 1 FROM pg_locks l \
             WHERE l.pid = a.pid AND l.locktype = 'advisory' AND l.granted)",
            [since.into()],
        ),
        DatabaseBackend::MySql => Statement::from_sql_and_values(
            backend,
            "SELECT CAST(COUNT(*) AS SIGNED) FROM performance_schema.metadata_locks \
             WHERE object_type = 'USER LEVEL LOCK' AND object_name = ? \
             AND lock_status = 'PENDING'",
            [lock.namespace().into()],
        ),
        _ => {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            assert!(
                !second.is_finished(),
                "the second starter finished while the first held the lock"
            );
            return;
        }
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_mins(1);
    loop {
        let waiting: i64 = db
            .query_one_raw(probe.clone())
            .await
            .expect("lock probe")
            .and_then(|row| row.try_get_by_index::<i64>(0).ok())
            .unwrap_or(0);
        if waiting > 0 {
            return;
        }
        assert!(
            !second.is_finished(),
            "the second starter finished without waiting for the lock"
        );
        assert!(
            tokio::time::Instant::now() < deadline,
            "the second starter never waited for the migration lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Two instances start on an upgraded database while one of them holds the migration lock:
/// the first stops inside the lock (in [`GateMigration`]), the second starts and is observed
/// waiting for the lock, then the first is released. Both succeed, the gate runs once (the
/// second starter found it applied), and every row is imported exactly once.
async fn concurrent_starts(first: &DatabaseConnection, second: &DatabaseConnection) {
    reset(first).await;
    PreAdoption::up(first, None)
        .await
        .expect("pre-adoption schema");
    seed_legacy(first).await;
    let before = legacy_snapshot(first).await;
    let lock = lock();
    let _gate_user = GATE_USER.lock().await;
    let gate = std::sync::Arc::new(Gate::new());
    *GATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(gate.clone());
    let start = |db: &DatabaseConnection| {
        let db = db.clone();
        let lock = lock.clone();
        tokio::spawn(
            async move { run_product_migrations::<Gated>(&db, every_forge_set(), &lock).await },
        )
    };
    let bound = std::time::Duration::from_mins(2);
    let one = start(first);
    tokio::time::timeout(bound, gate.inside.notified())
        .await
        .expect("the first starter reached the gate inside the lock");
    let since: String = if first.get_database_backend() == DatabaseBackend::Postgres {
        first
            .query_one_raw(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT CAST(clock_timestamp() AS TEXT)",
            ))
            .await
            .expect("server time")
            .and_then(|row| row.try_get_by_index::<String>(0).ok())
            .expect("server time")
    } else {
        String::new()
    };
    let two = start(second);
    wait_until_contending(first, &lock, &since, &two).await;
    assert_eq!(gate.entered.load(std::sync::atomic::Ordering::SeqCst), 1);
    gate.release.send_replace(true);
    tokio::time::timeout(bound, one)
        .await
        .expect("the first starter finished")
        .expect("first task")
        .expect("first starter");
    tokio::time::timeout(bound, two)
        .await
        .expect("the second starter finished")
        .expect("second task")
        .expect("second starter");
    *GATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    assert_eq!(
        gate.entered.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the second starter ran after the first committed"
    );
    assert_eq!(forge_snapshot(first).await, before);
    assert_eq!(
        history(first, FORGE_MIGRATION_TABLE).await,
        forge_entry_names()
    );
    assert_eq!(history(first, "seaql_migrations").await, names::<Gated>());
}

async fn run_all(db: &DatabaseConnection) {
    fresh_install(db).await;
    upgrade_then_rerun(db).await;
    precheck_failures_change_nothing(db).await;
    import_outcomes(db).await;
    derived_columns(db).await;
    reset(db).await;
}

#[tokio::test]
async fn sqlite_adoption() {
    let directory = aster_forge_test::temp::TestTempDir::new("forge-adoption");
    let options = common::sqlite_options(&directory, "adoption.db");
    let db = Database::connect(options.clone()).await.expect("sqlite");
    run_all(&db).await;
    let second = Database::connect(options).await.expect("sqlite");
    concurrent_starts(&db, &second).await;
    second.close().await.expect("close");
    db.close().await.expect("close");
}

async fn container_adoption(database: TestDatabase) {
    let db = database.connect().await;
    run_all(&db).await;
    let second = database.connect().await;
    concurrent_starts(&db, &second).await;
    second.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

#[tokio::test]
async fn postgres_adoption() {
    container_adoption(TestDatabase::postgres("forge_adoption").await).await;
}

#[tokio::test]
async fn mysql_adoption() {
    container_adoption(TestDatabase::mysql("forge_adoption").await).await;
}
