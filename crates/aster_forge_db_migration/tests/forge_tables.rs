//! Adopting the Forge tables, on every backend: a product whose shipped migrations created the
//! legacy unprefixed tables (the shapes `AsterDrive` and `AsterYggdrasil` ship) adds import
//! migrations, and [`run_product_migrations`] runs Forge first, then the product. Covered: a
//! fresh install, an upgrade with seeded rows (data equality), a rerun, pre-check failures that
//! change nothing, an interrupted import, and two starters at once. `SQLite` always runs;
//! `PostgreSQL` and `MySQL` use the shared test services (`MySQL` runs in CI).

mod common;

use aster_forge_db::{
    AuditLogCreate, AuditLogDbStore, MailOutboxCreate, MailOutboxDbStore, ScheduledTaskDbStore,
};
use aster_forge_db_migration::legacy::{self, LegacyImport, LegacyImportOutcome};
use aster_forge_db_migration::{
    FORGE_MIGRATION_TABLE, ForgeMigrationsError, MigrationLockOptions, run_product_migrations,
};
use aster_forge_mail::{MailTemplateCode, StoredMailPayload};
use aster_forge_tasks::ScheduledTaskCatalogEntry;
use chrono::{DateTime, TimeZone, Utc};
use common::TestDatabase;
use sea_orm_migration::async_trait::async_trait;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{
    ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, Statement,
};

/// A legacy table, its Forge table, and the columns compared after an import.
struct Moved {
    legacy: &'static str,
    forge: &'static str,
    columns: &'static [&'static str],
    key: &'static str,
}

const MOVED: [Moved; 4] = [
    Moved {
        legacy: "scheduled_tasks",
        forge: "aster_forge_scheduled_tasks",
        columns: &[
            "task_id",
            "namespace",
            "task_name",
            "display_name",
            "next_run_at",
            "claim_owner_id",
            "claim_expires_at",
            "last_claimed_at",
            "last_finished_at",
            "created_at",
            "updated_at",
        ],
        key: "task_id",
    },
    Moved {
        legacy: "mail_outbox",
        forge: "aster_forge_mail_outbox",
        columns: &[
            "id",
            "template_code",
            "to_address",
            "to_name",
            "payload_json",
            "status",
            "attempt_count",
            "next_attempt_at",
            "processing_started_at",
            "sent_at",
            "last_error",
            "created_at",
            "updated_at",
        ],
        key: "id",
    },
    Moved {
        legacy: "audit_logs",
        forge: "aster_forge_audit_logs",
        columns: &[
            "id",
            "user_id",
            "action",
            "entity_type",
            "entity_id",
            "entity_name",
            "details",
            "ip_address",
            "user_agent",
            "created_at",
        ],
        key: "id",
    },
    Moved {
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
    },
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
    vec![
        Box::new(LegacyTable {
            name: "m20260101_000001_runtime_leases",
            create: |manager| {
                vec![build(
                    manager,
                    &legacy::create_runtime_leases_table(manager.get_database_backend()),
                )]
            },
        }),
        Box::new(LegacyTable {
            name: "m20260101_000002_scheduled_tasks",
            create: |manager| {
                vec![
                    build(
                        manager,
                        &legacy::create_scheduled_tasks_table(manager.get_database_backend()),
                    ),
                    build(
                        manager,
                        &legacy::create_scheduled_tasks_namespace_name_unique_index(),
                    ),
                    build(manager, &legacy::create_scheduled_tasks_next_run_index()),
                ]
            },
        }),
        Box::new(LegacyTable {
            name: "m20260101_000003_mail_outbox",
            create: |manager| {
                vec![
                    build(
                        manager,
                        &legacy::create_mail_outbox_table(manager.get_database_backend()),
                    ),
                    build(manager, &legacy::create_mail_outbox_due_index()),
                    build(manager, &legacy::create_mail_outbox_processing_index()),
                    build(manager, &legacy::create_mail_outbox_sent_at_index()),
                ]
            },
        }),
        Box::new(LegacyTable {
            name: "m20260101_000004_audit_logs",
            create: |manager| {
                let mut statements = vec![build(
                    manager,
                    &legacy::create_audit_logs_table(manager.get_database_backend()),
                )];
                statements.extend(
                    legacy::create_audit_logs_base_indexes()
                        .iter()
                        .map(|index| build(manager, index)),
                );
                statements
            },
        }),
        Box::new(LegacyTable {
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
        }),
    ]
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
        migrations.extend([
            Box::new(Adopt {
                name: "m20261202_000001_discard_runtime_leases",
                import: LegacyImport::runtime_leases,
                discard: true,
            }) as Box<dyn MigrationTrait>,
            Box::new(Adopt {
                name: "m20261202_000002_import_scheduled_tasks",
                import: LegacyImport::scheduled_tasks,
                discard: false,
            }),
            Box::new(Adopt {
                name: "m20261202_000003_import_mail_outbox",
                import: LegacyImport::mail_outbox,
                discard: false,
            }),
            Box::new(Adopt {
                name: "m20261202_000004_import_audit_logs",
                import: LegacyImport::audit_logs,
                discard: false,
            }),
            Box::new(Adopt {
                name: "m20261202_000005_import_system_config",
                import: LegacyImport::system_config,
                discard: false,
            }),
        ]);
        migrations
    }
}

fn lock() -> MigrationLockOptions {
    MigrationLockOptions::new("aster-forge-db-migration-adoption-test")
}

async fn reset(db: &DatabaseConnection) {
    for table in [
        "runtime_leases",
        "scheduled_tasks",
        "mail_outbox",
        "audit_logs",
        "system_config",
        "aster_forge_runtime_leases",
        "aster_forge_scheduled_tasks",
        "aster_forge_mail_outbox",
        "aster_forge_audit_logs",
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
        .extend(aster_forge_db_migration::runtime_lease_migrations())
        .extend(aster_forge_db_migration::scheduled_task_migrations())
        .extend(aster_forge_db_migration::mail_outbox_migrations())
        .extend(aster_forge_db_migration::audit_log_migrations())
        .extend(aster_forge_db_migration::system_config_migrations())
}

/// The recorded names of every Forge entry, sorted.
fn forge_entry_names() -> Vec<String> {
    let mut names: Vec<String> = [
        "com.astercosm.forge.runtime/m20261202_000100_runtime_leases",
        "com.astercosm.forge.tasks/m20261202_000101_scheduled_tasks",
        "com.astercosm.forge.mail/m20261202_000102_mail_outbox",
        "com.astercosm.forge.audit/m20261202_000103_audit_logs",
        "com.astercosm.forge.config/m20261202_000104_system_config",
    ]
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
    for statement in [
        seed_runtime_leases(backend),
        seed_scheduled_tasks(backend),
        seed_mail_outbox(backend),
        seed_audit_logs(backend),
        seed_system_config(backend),
    ] {
        db.execute_raw(statement).await.expect("seed legacy row");
    }
}

fn seed_runtime_leases(backend: DatabaseBackend) -> Statement {
    insert(
        backend,
        "runtime_leases",
        &[
            "lease_id",
            "owner_id",
            "expires_at",
            "last_renewed_at",
            "created_at",
            "updated_at",
        ],
        vec![vec![
            "lease.a".into(),
            "node-a".into(),
            at(60).into(),
            at(0).into(),
            at(0).into(),
            at(0).into(),
        ]],
    )
}

fn seed_scheduled_tasks(backend: DatabaseBackend) -> Statement {
    insert(
        backend,
        "scheduled_tasks",
        MOVED[0].columns,
        vec![
            vec![
                "core:cleanup".into(),
                "core".into(),
                "cleanup".into(),
                "Cleanup".into(),
                at(3_600).into(),
                Option::<String>::None.into(),
                Option::<DateTime<Utc>>::None.into(),
                Option::<DateTime<Utc>>::None.into(),
                Option::<DateTime<Utc>>::None.into(),
                at(0).into(),
                at(0).into(),
            ],
            vec![
                "core:report".into(),
                "core".into(),
                "report".into(),
                "Report".into(),
                at(7_200).into(),
                Some("node-b".to_owned()).into(),
                Some(at(120)).into(),
                Some(at(60)).into(),
                Some(at(30)).into(),
                at(1).into(),
                at(2).into(),
            ],
        ],
    )
}

fn seed_mail_outbox(backend: DatabaseBackend) -> Statement {
    insert(
        backend,
        "mail_outbox",
        MOVED[1].columns,
        vec![
            vec![
                7_i64.into(),
                "login_email_code".into(),
                "a@example.com".into(),
                Some("A".to_owned()).into(),
                "{\"code\":\"1\"}".into(),
                "pending".into(),
                0_i32.into(),
                at(10).into(),
                Option::<DateTime<Utc>>::None.into(),
                Option::<DateTime<Utc>>::None.into(),
                Option::<String>::None.into(),
                at(0).into(),
                at(0).into(),
            ],
            vec![
                9_i64.into(),
                "login_email_code".into(),
                "b@example.com".into(),
                Option::<String>::None.into(),
                "{}".into(),
                "sent".into(),
                2_i32.into(),
                at(20).into(),
                Some(at(21)).into(),
                Some(at(22)).into(),
                Some("retry".to_owned()).into(),
                at(1).into(),
                at(22).into(),
            ],
        ],
    )
}

fn seed_audit_logs(backend: DatabaseBackend) -> Statement {
    insert(
        backend,
        "audit_logs",
        MOVED[2].columns,
        vec![
            vec![
                3_i64.into(),
                0_i64.into(),
                "system.start".into(),
                "system".into(),
                Option::<i64>::None.into(),
                Option::<String>::None.into(),
                Option::<String>::None.into(),
                Option::<String>::None.into(),
                Option::<String>::None.into(),
                at(0).into(),
            ],
            vec![
                40_i64.into(),
                42_i64.into(),
                "user.login".into(),
                "user".into(),
                Some(42_i64).into(),
                Some("alice".to_owned()).into(),
                Some("{\"ok\":true}".to_owned()).into(),
                Some("127.0.0.1".to_owned()).into(),
                Some("test".to_owned()).into(),
                at(5).into(),
            ],
        ],
    )
}

fn seed_system_config(backend: DatabaseBackend) -> Statement {
    insert(
        backend,
        "system_config",
        MOVED[3].columns,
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

/// The stores work on the imported tables, and new rows get ids past the imported ones (the
/// `PostgreSQL` identity sequences moved).
async fn stores_continue(db: &DatabaseConnection) {
    let now = Utc::now();
    let mail = MailOutboxDbStore::new(db.clone())
        .create(MailOutboxCreate {
            template_code: MailTemplateCode::LoginEmailCode,
            to_address: "new@example.com".to_owned(),
            to_name: None,
            payload_json: StoredMailPayload::from("{}".to_owned()),
            next_attempt_at: now,
            now,
        })
        .await
        .expect("new mail after the import");
    assert!(mail.id > 9, "{}", mail.id);
    AuditLogDbStore::new(db.clone())
        .create(AuditLogCreate {
            user_id: 0,
            action: "after.import".to_owned(),
            entity_type: "test".to_owned(),
            entity_id: None,
            entity_name: None,
            details: None,
            ip_address: None,
            user_agent: None,
            created_at: now,
        })
        .await
        .expect("new audit row after the import");
    assert_eq!(count(db, "aster_forge_audit_logs").await, 3);
    ScheduledTaskDbStore::new(db.clone())
        .ensure_task(ScheduledTaskCatalogEntry {
            namespace: "core",
            task_name: "cleanup",
            display_name: "Cleanup",
            first_run_at: now,
        })
        .await
        .expect("an imported task is found, not duplicated");
    assert_eq!(count(db, "aster_forge_scheduled_tasks").await, 2);
}

/// The ids of `table`, in numeric order (`rows` orders by the text cast, which a locale may
/// sort ignoring the minus sign).
async fn audit_ids(db: &DatabaseConnection, table: &str) -> Vec<i64> {
    let mut ids: Vec<i64> = rows(db, table, &["id"], "id")
        .await
        .into_iter()
        .map(|row| {
            row[0]
                .as_deref()
                .and_then(|id| id.parse().ok())
                .expect("numeric id")
        })
        .collect();
    ids.sort_unstable();
    ids
}

async fn new_audit_id(db: &DatabaseConnection) -> i64 {
    AuditLogDbStore::new(db.clone())
        .create(AuditLogCreate {
            user_id: 0,
            action: "after.import".to_owned(),
            entity_type: "test".to_owned(),
            entity_id: None,
            entity_name: None,
            details: None,
            ip_address: None,
            user_agent: None,
            created_at: Utc::now(),
        })
        .await
        .expect("new audit row after the import")
        .id
}

/// Imported ids that leave no positive maximum (an empty legacy table, or one whose rows all
/// have ids below 1) still let new rows be inserted: the `PostgreSQL` sequence restarts at 1,
/// never at 0 or below its minimum.
async fn ids_below_one_restart_the_sequence(db: &DatabaseConnection) {
    reset(db).await;
    PreAdoption::up(db, None)
        .await
        .expect("pre-adoption schema");
    run_product_migrations::<Adopted>(db, every_forge_set(), &lock())
        .await
        .expect("empty import");
    assert_eq!(new_audit_id(db).await, 1, "empty legacy table");

    for ids in [&[-1_i64][..], &[-5, 0][..]] {
        reset(db).await;
        PreAdoption::up(db, None)
            .await
            .expect("pre-adoption schema");
        // A stored 0 survives only with `NO_AUTO_VALUE_ON_ZERO` on `MySQL`: a statement-scoped
        // hint, so the pooled session is left as it was.
        let mysql_hint = if db.get_database_backend() == DatabaseBackend::MySql {
            let mode: String = db
                .query_one_raw(Statement::from_string(
                    DatabaseBackend::MySql,
                    "SELECT @@SESSION.sql_mode",
                ))
                .await
                .expect("sql_mode")
                .and_then(|row| row.try_get_by_index::<String>(0).ok())
                .unwrap_or_default();
            let mode = if mode.is_empty() {
                "NO_AUTO_VALUE_ON_ZERO".to_owned()
            } else {
                format!("{mode},NO_AUTO_VALUE_ON_ZERO")
            };
            Some(format!("INSERT /*+ SET_VAR(sql_mode = '{mode}') */ "))
        } else {
            None
        };
        for &id in ids {
            let mut seed = insert(
                db.get_database_backend(),
                "audit_logs",
                MOVED[2].columns,
                vec![vec![
                    id.into(),
                    0_i64.into(),
                    "legacy".into(),
                    "test".into(),
                    Option::<i64>::None.into(),
                    Option::<String>::None.into(),
                    Option::<String>::None.into(),
                    Option::<String>::None.into(),
                    Option::<String>::None.into(),
                    at(0).into(),
                ]],
            );
            if let Some(hint) = &mysql_hint {
                seed.sql = seed.sql.replacen("INSERT ", hint, 1);
            }
            db.execute_raw(seed).await.expect("seed legacy audit row");
        }
        assert_eq!(audit_ids(db, "audit_logs").await, ids, "{ids:?} seeded");
        run_product_migrations::<Adopted>(db, every_forge_set(), &lock())
            .await
            .expect("import ids below one");
        assert_eq!(
            audit_ids(db, "aster_forge_audit_logs").await,
            ids,
            "{ids:?} imported unchanged"
        );
        let next = new_audit_id(db).await;
        assert!(next >= 1, "{ids:?}: next id {next}");
        if db.get_database_backend() == DatabaseBackend::Postgres {
            assert_eq!(next, 1, "{ids:?}");
        }
    }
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
    assert!(!has_table(db, "runtime_leases").await);
    assert!(has_table(db, "aster_forge_runtime_leases").await);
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
    assert!(!has_table(db, "runtime_leases").await, "leases discarded");
    assert_eq!(count(db, "aster_forge_runtime_leases").await, 0);

    let after = forge_snapshot(db).await;
    run_product_migrations::<Adopted>(db, every_forge_set(), &lock())
        .await
        .expect("rerun");
    assert_eq!(forge_snapshot(db).await, after, "a rerun changes nothing");
    assert_eq!(history(db, "seaql_migrations").await, names::<Adopted>());
    stores_continue(db).await;
}

/// `PostgreSQL` keeps quoted names case-sensitive: a legacy `"ACTION"` next to `action` is
/// another column, refused as unexpected; the source table and its rows are kept.
async fn case_variant_column_is_refused(
    db: &DatabaseConnection,
    audit_before: &[Vec<Option<String>>],
) {
    if db.get_database_backend() != DatabaseBackend::Postgres {
        return;
    }
    db.execute_unprepared("ALTER TABLE audit_logs ADD COLUMN \"ACTION\" VARCHAR(16)")
        .await
        .expect("case-variant column");
    db.execute_unprepared("UPDATE audit_logs SET \"ACTION\" = 'kept'")
        .await
        .expect("case-variant data");
    let error = run_product_migrations::<Adopted>(db, every_forge_set(), &lock())
        .await
        .expect_err("case-variant column");
    assert!(error.to_string().contains("ACTION"), "{error}");
    assert!(
        has_table(db, "audit_logs").await,
        "the source table is kept"
    );
    assert_eq!(
        rows(db, "audit_logs", MOVED[2].columns, "id").await,
        audit_before
    );
    db.execute_unprepared("ALTER TABLE audit_logs DROP COLUMN \"ACTION\"")
        .await
        .expect("drop case-variant column");
}

/// Checks that fail before the failing import changes anything: an unexpected legacy column
/// (on `PostgreSQL` also one differing from an expected column only in case), and a legacy row
/// colliding on a unique key with a different Forge row. The failing import keeps its source
/// table and rows; imports that finished before it stay done where the backend committed them
/// (`MySQL`, whose DDL is not transactional) and are rolled back with the run elsewhere. Fixing
/// the cause and rerunning adopts.
async fn precheck_failures_change_nothing(db: &DatabaseConnection) {
    reset(db).await;
    PreAdoption::up(db, None)
        .await
        .expect("pre-adoption schema");
    seed_legacy(db).await;
    db.execute_unprepared("ALTER TABLE audit_logs ADD COLUMN extra_note VARCHAR(16)")
        .await
        .expect("extra column");
    let audit_before = rows(db, "audit_logs", MOVED[2].columns, "id").await;
    let error = run_product_migrations::<Adopted>(db, every_forge_set(), &lock())
        .await
        .expect_err("unexpected column");
    assert!(
        matches!(&error, ForgeMigrationsError::ProductMigrations(_))
            && error.to_string().contains("extra_note"),
        "{error}"
    );
    assert_eq!(
        rows(db, "audit_logs", MOVED[2].columns, "id").await,
        audit_before
    );
    assert!(
        !has_table(db, "aster_forge_audit_logs").await
            || count(db, "aster_forge_audit_logs").await == 0,
        "nothing imported"
    );
    assert!(
        !history(db, "seaql_migrations")
            .await
            .contains(&"m20261202_000004_import_audit_logs".to_owned())
    );
    db.execute_unprepared("ALTER TABLE audit_logs DROP COLUMN extra_note")
        .await
        .expect("drop extra column");

    case_variant_column_is_refused(db, &audit_before).await;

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
    let config_before = rows(db, "system_config", MOVED[3].columns, "id").await;
    let error = run_product_migrations::<Adopted>(db, every_forge_set(), &lock())
        .await
        .expect_err("unique conflict");
    assert!(error.to_string().contains("collide"), "{error}");
    assert_eq!(
        rows(db, "system_config", MOVED[3].columns, "id").await,
        config_before
    );
    let audit_imported = history(db, "seaql_migrations")
        .await
        .contains(&"m20261202_000004_import_audit_logs".to_owned());
    assert_eq!(
        audit_imported,
        db.get_database_backend() == DatabaseBackend::MySql,
        "the earlier audit import stays done only where it was committed"
    );
    assert_eq!(has_table(db, "audit_logs").await, !audit_imported);
    assert_eq!(count(db, "aster_forge_system_config").await, 1);
    db.execute_unprepared("DELETE FROM aster_forge_system_config WHERE id = 900")
        .await
        .expect("remove conflict");
    run_product_migrations::<Adopted>(db, every_forge_set(), &lock())
        .await
        .expect("adopt after fixing the causes");
    assert!(!has_table(db, "audit_logs").await);
    assert_eq!(count(db, "aster_forge_audit_logs").await, 2);
    assert_eq!(count(db, "aster_forge_system_config").await, 2);
}

/// The import outcomes, called directly: an interruption after the copy (rows present, legacy
/// table not dropped yet) resumes by only dropping; a second call finds nothing.
async fn interrupted_import_resumes(db: &DatabaseConnection) {
    reset(db).await;
    PreAdoption::up(db, None)
        .await
        .expect("pre-adoption schema");
    seed_legacy(db).await;
    run_product_migrations::<PreAdoption>(db, every_forge_set(), &lock())
        .await
        .expect("forge tables");
    let manager = SchemaManager::new(db);
    let import = LegacyImport::audit_logs();
    db.execute_unprepared(
        "INSERT INTO aster_forge_audit_logs SELECT * FROM audit_logs WHERE id = 3",
    )
    .await
    .expect("half copied");
    // An imported row must be identical: a different one under the same key is a conflict.
    db.execute_unprepared("UPDATE aster_forge_audit_logs SET action = 'changed' WHERE id = 3")
        .await
        .expect("diverge");
    let error = import.run(&manager).await.expect_err("diverged row");
    assert!(
        matches!(
            &error,
            aster_forge_db_migration::legacy::LegacyImportError::Conflicts { key, rows: 1, .. }
                if key == &vec!["id".to_owned()]
        ),
        "{error}"
    );
    db.execute_unprepared("UPDATE aster_forge_audit_logs SET action = 'system.start' WHERE id = 3")
        .await
        .expect("restore");
    // Naming the Forge table as the source is refused before anything changes.
    for result in [
        LegacyImport::audit_logs()
            .from_table("aster_forge_audit_logs")
            .run(&manager)
            .await,
        LegacyImport::audit_logs()
            .from_table("aster_forge_audit_logs")
            .discard(&manager)
            .await,
    ] {
        assert!(matches!(
            result,
            Err(aster_forge_db_migration::legacy::LegacyImportError::SameTable { .. })
        ));
    }
    assert!(has_table(db, "aster_forge_audit_logs").await);
    assert_eq!(
        import.run(&manager).await.expect("resume"),
        LegacyImportOutcome::Imported {
            inserted: 1,
            already_present: 1
        }
    );
    assert_eq!(
        import.run(&manager).await.expect("again"),
        LegacyImportOutcome::NoLegacyTable
    );
    assert_eq!(
        LegacyImport::runtime_leases()
            .discard(&manager)
            .await
            .expect("discard"),
        LegacyImportOutcome::Discarded
    );
    assert_eq!(
        LegacyImport::runtime_leases()
            .discard(&manager)
            .await
            .expect("discard again"),
        LegacyImportOutcome::NoLegacyTable
    );
    let renamed = LegacyImport::system_config().from_table("product_settings");
    assert_eq!(renamed.source(), "product_settings");
    assert_eq!(renamed.target(), "aster_forge_system_config");
    assert_eq!(
        renamed.run(&manager).await.expect("no such table"),
        LegacyImportOutcome::NoLegacyTable
    );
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
    interrupted_import_resumes(db).await;
    ids_below_one_restart_the_sequence(db).await;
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
