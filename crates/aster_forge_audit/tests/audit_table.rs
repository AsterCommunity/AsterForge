//! The audit table through its public API, on every backend (`SQLite` always; `PostgreSQL` and
//! `MySQL` with `database-container-tests`). Tables are created only by this crate's migrations,
//! through `run_product_migrations`.
//!
//! - **Startup contract**: the audit set yields a `ForgeReady` the store connects from; without
//!   it, or with a column missing, startup fails naming exactly the gap; extending the domain
//!   twice is refused before any database access; history entries the build does not know are
//!   refused as unknown.
//! - **Facade**: a round trip at the field limits, and every store operation at its boundaries.
//! - **Returned entries**: what a create returns is the stored row, and a failure after the insert
//!   cannot report a stored row as failed (#211).
//! - **Adoption**: the legacy `audit_logs` table imported by `legacy::import()`.

mod common;

use aster_forge_audit::{
    AuditLogCreate, AuditLogEntry, AuditLogField, AuditLogFieldProblem, AuditLogQuery,
    AuditLogStore, AuditLogStoreError, DOMAIN, legacy, migrations,
};
use aster_forge_db::schema::{
    ForgeStore, SchemaCheckError, SchemaGap, SchemaPreflight, SchemaPreflightError,
};
use aster_forge_db::{DatabaseErrorKind, transaction};
use aster_forge_db_migration::legacy::{LegacyImportError, LegacyImportOutcome};
use aster_forge_db_migration::{
    FORGE_MIGRATION_TABLE, ForgeMigrations, ForgeMigrationsAssemblyError, ForgeMigrationsError,
    run_product_migrations,
};
use chrono::{DateTime, Duration, Utc};
use common::{Backend, NoProduct, TestDatabase, at, lock, migrate_audit};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use sea_orm_migration::prelude::*;

const TABLE: &str = "aster_forge_audit_logs";

fn request(action: &str, created_at: DateTime<Utc>) -> AuditLogCreate {
    AuditLogCreate {
        user_id: 42,
        action: action.to_owned(),
        entity_type: "system".to_owned(),
        entity_id: Some(7),
        entity_name: Some("server".to_owned()),
        details: Some(r#"{"ok":true}"#.to_owned()),
        ip_address: Some("127.0.0.1".to_owned()),
        user_agent: Some("test".to_owned()),
        created_at,
    }
}

fn long(prefix: &str, length: usize) -> String {
    let mut value = prefix.to_owned();
    while value.len() < length {
        value.push('x');
    }
    value
}

fn query(limit: u64) -> AuditLogQuery<'static> {
    AuditLogQuery {
        user_id: None,
        action: None,
        entity_type: None,
        entity_id: None,
        after: None,
        before: None,
        limit,
        cursor: None,
    }
}

fn utc(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("timestamp")
        .to_utc()
}

async fn has_table(db: &DatabaseConnection, table: &str) -> bool {
    SchemaManager::new(db)
        .has_table(table)
        .await
        .expect("table check")
}

async fn count_rows(db: &DatabaseConnection, table: &str) -> i64 {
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

// --- Startup contract -------------------------------------------------------------------------

/// An empty database plus the audit set gives a `ForgeReady` the store connects from, and the
/// store works.
async fn the_audit_set_makes_the_store_ready(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let ready = migrate_audit(&database.db).await.expect("migrate");
    assert_eq!(
        ready
            .tables()
            .iter()
            .map(aster_forge_db::TableSpec::table)
            .collect::<Vec<_>>(),
        [TABLE]
    );
    let store = AuditLogStore::connect(&ready).expect("store");
    store
        .create(request("server_start", Utc::now()))
        .await
        .expect("write");
    // A runtime that runs no migrations gets the same proof from the preflight.
    let preflight = SchemaPreflight::new(&database.db)
        .require::<AuditLogStore>()
        .run()
        .await
        .expect("preflight");
    AuditLogStore::connect(&preflight).expect("store from the preflight");
    database.cleanup().await;
}

/// Without the audit set, the store refuses to connect and names exactly the missing table and
/// the domain to extend; the preflight reports the same table missing on the database.
async fn without_the_audit_set_the_table_is_missing(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let ready = run_product_migrations::<NoProduct>(&database.db, ForgeMigrations::new(), &lock())
        .await
        .expect("no domain");
    let error = AuditLogStore::connect(&ready).expect_err("audit not extended");
    assert_eq!(error.domain(), &DOMAIN);
    assert_eq!(error.unverified(), [SchemaGap::Table(TABLE)]);
    assert!(
        error.store().ends_with("AuditLogStore"),
        "{}",
        error.store()
    );
    assert!(
        error
            .to_string()
            .contains("extend `com.astercosm.forge.audit`'s migrations"),
        "{error}"
    );

    let error = SchemaPreflight::new(&database.db)
        .require::<AuditLogStore>()
        .run()
        .await
        .expect_err("no table");
    let SchemaPreflightError::Check(SchemaCheckError::SchemaOutdated(outdated)) = error else {
        panic!("expected a schema gap, got {error:?}");
    };
    assert_eq!(outdated.gaps(), [SchemaGap::Table(TABLE)]);
    database.cleanup().await;
}

/// A column dropped after the migrations ran fails the next startup with exactly that column.
async fn a_dropped_column_fails_startup_with_that_column(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    migrate_audit(&database.db).await.expect("migrate");
    database
        .db
        .execute_unprepared(&format!("ALTER TABLE {TABLE} DROP COLUMN user_agent"))
        .await
        .expect("drop column");
    let error = migrate_audit(&database.db).await.expect_err("column gone");
    let ForgeMigrationsError::Schema(SchemaCheckError::SchemaOutdated(outdated)) = &error else {
        panic!("expected a schema gap, got {error:?}");
    };
    assert_eq!(
        outdated.gaps(),
        [SchemaGap::Columns {
            table: TABLE,
            columns: vec!["user_agent"],
        }]
    );
    let error = SchemaPreflight::new(&database.db)
        .require::<AuditLogStore>()
        .run()
        .await
        .expect_err("column gone");
    let SchemaPreflightError::Check(SchemaCheckError::SchemaOutdated(outdated)) = error else {
        panic!("expected a schema gap, got {error:?}");
    };
    assert_eq!(
        outdated.gaps(),
        [SchemaGap::Columns {
            table: TABLE,
            columns: vec!["user_agent"],
        }],
        "the preflight names exactly the dropped column"
    );
    database.cleanup().await;
}

/// Extending the audit domain twice is an assembly error before any database access.
async fn extending_audit_twice_is_refused(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let error = run_product_migrations::<NoProduct>(
        &database.db,
        ForgeMigrations::new()
            .extend(migrations())
            .extend(migrations()),
        &lock(),
    )
    .await
    .expect_err("audit twice");
    assert!(
        matches!(
            &error,
            ForgeMigrationsError::Assembly(ForgeMigrationsAssemblyError::DuplicateDomain(domain))
                if domain == &DOMAIN
        ),
        "{error:?}"
    );
    assert!(
        !has_table(&database.db, FORGE_MIGRATION_TABLE).await,
        "nothing touched the database"
    );
    assert!(!has_table(&database.db, TABLE).await);
    database.cleanup().await;
}

/// History entries this build does not know stop startup before any change: an audit entry from
/// a newer build, and the audit entries when the domain is no longer extended.
async fn unknown_audit_history_is_refused(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    migrate_audit(&database.db).await.expect("migrate");

    let error = run_product_migrations::<NoProduct>(&database.db, ForgeMigrations::new(), &lock())
        .await
        .expect_err("audit dropped from the build");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("expected unknown history, got {error:?}");
    };
    assert_eq!(
        unknown.unknown,
        ["com.astercosm.forge.audit/m20261204_000001_audit_logs"]
    );

    let future = "com.astercosm.forge.audit/m20991231_000001_future";
    database
        .db
        .execute_raw(Statement::from_sql_and_values(
            database.backend(),
            match database.backend() {
                DatabaseBackend::Postgres => {
                    "INSERT INTO aster_forge_migrations (version, applied_at) VALUES ($1, 0)"
                }
                _ => "INSERT INTO aster_forge_migrations (version, applied_at) VALUES (?, 0)",
            },
            [future.into()],
        ))
        .await
        .expect("record a future entry");
    let error = migrate_audit(&database.db)
        .await
        .expect_err("entry from a newer build");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("expected unknown history, got {error:?}");
    };
    assert_eq!(unknown.unknown, [future]);
    database.cleanup().await;
}

// --- Facade -----------------------------------------------------------------------------------

/// Every field at its limit, microsecond timestamps and extreme ids read back unchanged.
async fn facade_round_trip(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let full = AuditLogCreate {
        user_id: i64::MAX,
        action: long("action.", 64),
        entity_type: long("entity", 64),
        entity_id: Some(i64::MIN),
        entity_name: Some(long("Entity ", 255)),
        details: Some(format!("{{\"d\":\"{}\"}}", long("d", 10_000))),
        ip_address: Some(long("2001:db8::", 128)),
        user_agent: Some(long("Agent/", 512)),
        created_at: at(120, 500_001),
    };
    let sparse = AuditLogCreate {
        user_id: 0,
        action: "a".to_owned(),
        entity_type: "t".to_owned(),
        entity_id: None,
        entity_name: None,
        details: None,
        ip_address: None,
        user_agent: None,
        created_at: at(0, 1),
    };
    let mut written = Vec::new();
    for create in [full.clone(), sparse.clone()] {
        let entry = store.create(create.clone()).await.expect("create");
        assert_eq!(
            AuditLogCreate {
                user_id: entry.user_id,
                action: entry.action.clone(),
                entity_type: entry.entity_type.clone(),
                entity_id: entry.entity_id,
                entity_name: entry.entity_name.clone(),
                details: entry.details.clone(),
                ip_address: entry.ip_address.clone(),
                user_agent: entry.user_agent.clone(),
                created_at: entry.created_at,
            },
            create
        );
        written.push(entry);
    }
    let read: Vec<AuditLogEntry> = store
        .find_with_filters_cursor(query(10))
        .await
        .expect("read")
        .items;
    assert_eq!(read, written, "newest first, field by field");
    database.cleanup().await;
}

/// Counts are over `[start, end)`; action filters with no actions count nothing; distinct users
/// leave out the system actor `0`; deletion is strictly before the cutoff.
async fn counts_and_deletes_at_their_bounds(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let start = at(10, 0);
    let end = at(20, 0);
    let one_micro = Duration::microseconds(1);
    let mut rows = Vec::new();
    for (user_id, action, created_at) in [
        (1, "login", start - one_micro),
        (1, "login", start),
        (2, "login", start + Duration::seconds(1)),
        (0, "login", start + Duration::seconds(2)),
        (3, "update", end - one_micro),
        (4, "login", end),
    ] {
        rows.push(AuditLogCreate {
            user_id,
            ..request(action, created_at)
        });
    }
    store.create_many(rows).await.expect("fixtures");

    assert_eq!(
        store
            .count_created_between(start, end)
            .await
            .expect("count"),
        4
    );
    assert_eq!(
        store
            .count_created_between(start, start)
            .await
            .expect("empty window"),
        0
    );
    assert_eq!(
        store
            .count_created_between_with_actions(start, end, &["login"])
            .await
            .expect("count login"),
        3
    );
    assert_eq!(
        store
            .count_created_between_with_actions(start, end, &["login", "update"])
            .await
            .expect("count both"),
        4
    );
    assert_eq!(
        store
            .count_created_between_with_actions(start, end, &[])
            .await
            .expect("no actions"),
        0
    );
    assert_eq!(
        store
            .count_distinct_users_created_between_with_actions(start, end, &["login", "update"])
            .await
            .expect("distinct"),
        3,
        "users 1, 2 and 3; the system actor 0 does not count"
    );
    assert_eq!(
        store
            .count_distinct_users_created_between_with_actions(start, end, &[])
            .await
            .expect("distinct, no actions"),
        0
    );
    assert_eq!(
        store
            .count_distinct_users_created_between_with_actions(end, end, &["login"])
            .await
            .expect("distinct, empty window"),
        0
    );

    assert_eq!(store.delete_before(start).await.expect("delete"), 1);
    assert_eq!(store.delete_before(start).await.expect("again"), 0);
    assert_eq!(
        store
            .count_created_between(start - Duration::days(1), end + Duration::days(1))
            .await
            .expect("remaining"),
        5,
        "the row exactly at the cutoff stays"
    );
    database.cleanup().await;
}

/// Pages are newest first by `(created_at, id)`: rows sharing a timestamp page by id, the
/// cursor continues exactly after the last row, filters combine, and the limit is clamped to
/// `1..=200`.
async fn cursor_pages_filter_and_clamp(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let same = at(50, 0);
    let mut fixtures = Vec::new();
    for index in 0..5 {
        fixtures.push(AuditLogCreate {
            user_id: 1,
            ..request("login", same)
        });
        fixtures.push(AuditLogCreate {
            user_id: 2,
            entity_type: "profile".to_owned(),
            entity_id: Some(index),
            ..request("update", at(index, 0))
        });
    }
    store.create_many(fixtures).await.expect("fixtures");

    let mut seen = Vec::new();
    let mut cursor = None;
    loop {
        let page = store
            .find_with_filters_cursor(AuditLogQuery {
                action: Some("login"),
                limit: 2,
                cursor,
                ..query(2)
            })
            .await
            .expect("page");
        assert_eq!(page.total, 5, "the total ignores the cursor");
        assert!(page.items.len() <= 2);
        seen.extend(page.items.iter().map(|item| item.id));
        cursor = page.items.last().map(|item| (item.created_at, item.id));
        if !page.has_more {
            break;
        }
    }
    assert_eq!(seen.len(), 5, "every row exactly once: {seen:?}");
    assert!(seen.windows(2).all(|pair| pair[0] > pair[1]), "{seen:?}");

    let filtered = store
        .find_with_filters_cursor(AuditLogQuery {
            user_id: Some(2),
            action: Some("update"),
            entity_type: Some("profile"),
            entity_id: Some(3),
            after: Some(at(3, 0)),
            before: Some(at(3, 0)),
            ..query(10)
        })
        .await
        .expect("filtered");
    assert_eq!(filtered.total, 1, "after and before are inclusive");
    assert_eq!(filtered.items[0].entity_id, Some(3));

    let zero = store
        .find_with_filters_cursor(query(0))
        .await
        .expect("zero");
    assert_eq!(zero.items.len(), 1, "a zero limit is one");
    assert!(zero.has_more);
    let many: Vec<AuditLogCreate> = (0..201).map(|_| request("bulk", at(100, 0))).collect();
    store.create_many(many).await.expect("bulk");
    let capped = store
        .find_with_filters_cursor(query(500))
        .await
        .expect("cap");
    assert_eq!(capped.items.len(), 200, "the limit is capped at 200");
    assert_eq!(capped.total, 211);
    assert!(capped.has_more);
    database.cleanup().await;
}

/// Invalid requests insert nothing, even inside a batch; an empty batch is accepted.
async fn invalid_requests_write_nothing(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let error = store
        .create(AuditLogCreate {
            action: String::new(),
            ..request("x", Utc::now())
        })
        .await
        .expect_err("empty action");
    assert!(
        matches!(
            error,
            AuditLogStoreError::InvalidEntry {
                field: AuditLogField::Action,
                problem: AuditLogFieldProblem::Empty
            }
        ),
        "{error:?}"
    );
    store.create_many(Vec::new()).await.expect("empty batch");
    let error = store
        .create_many(vec![
            request("valid", Utc::now()),
            AuditLogCreate {
                action: long("a", 65),
                ..request("x", Utc::now())
            },
        ])
        .await
        .expect_err("one invalid request");
    assert!(
        matches!(
            error,
            AuditLogStoreError::InvalidEntry {
                field: AuditLogField::Action,
                problem: AuditLogFieldProblem::TooLong { max_bytes: 64 }
            }
        ),
        "{error:?}"
    );
    assert_eq!(count_rows(&database.db, TABLE).await, 0);
    database.cleanup().await;
}

/// The `_in` variants commit and roll back with the product's transaction, taken as the
/// transaction itself or lent through a `TransactionRef` (as `aster_forge_auth`'s witness lends
/// it).
async fn writes_follow_the_product_transaction(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let txn = transaction::begin(&database.db).await.expect("begin");
    store
        .create_in(&txn, request("rolled_back", Utc::now()))
        .await
        .expect("write");
    store
        .create_many_in(
            &transaction::TransactionRef::new(&txn),
            vec![request("rolled_back", Utc::now())],
        )
        .await
        .expect("write many");
    transaction::rollback(txn).await.expect("rollback");
    assert_eq!(count_rows(&database.db, TABLE).await, 0);

    let txn = transaction::begin(&database.db).await.expect("begin");
    let entry = store
        .create_in(&txn, request("committed", Utc::now()))
        .await
        .expect("write");
    store
        .create_many_in(
            &transaction::TransactionRef::new(&txn),
            vec![request("committed", Utc::now()); 2],
        )
        .await
        .expect("write many");
    transaction::commit(txn).await.expect("commit");
    assert_eq!(count_rows(&database.db, TABLE).await, 3);
    assert_eq!(entry.action, "committed");
    database.cleanup().await;
}

// --- Adoption of the legacy table -------------------------------------------------------------

/// A shipped product migration creating the legacy table with the frozen builders.
struct LegacyAuditLogs;

impl MigrationName for LegacyAuditLogs {
    fn name(&self) -> &'static str {
        "m20260101_000001_audit_logs"
    }
}

#[sea_orm_migration::async_trait::async_trait]
impl MigrationTrait for LegacyAuditLogs {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(legacy::create_audit_logs_table(
                manager.get_database_backend(),
            ))
            .await?;
        for index in legacy::create_audit_logs_base_indexes() {
            manager.create_index(index).await?;
        }
        Ok(())
    }
}

/// The adoption migration.
struct ImportAuditLogs;

impl MigrationName for ImportAuditLogs {
    fn name(&self) -> &'static str {
        "m20261204_000001_import_audit_logs"
    }
}

#[sea_orm_migration::async_trait::async_trait]
impl MigrationTrait for ImportAuditLogs {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        legacy::import().run(manager).await?;
        Ok(())
    }
}

struct PreAdoption;

impl MigratorTrait for PreAdoption {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(LegacyAuditLogs)]
    }
}

struct Adopted;

impl MigratorTrait for Adopted {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(LegacyAuditLogs), Box::new(ImportAuditLogs)]
    }
}

async fn adopt(
    db: &DatabaseConnection,
) -> Result<aster_forge_db::ForgeReady, ForgeMigrationsError> {
    run_product_migrations::<Adopted>(db, ForgeMigrations::new().extend(migrations()), &lock())
        .await
}

const LEGACY_COLUMNS: [&str; 10] = [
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
];

/// Seeds the legacy table with explicit ids; `MySQL` keeps a stored `0` only with
/// `NO_AUTO_VALUE_ON_ZERO`, set by a statement-scoped hint.
async fn seed_legacy(db: &DatabaseConnection, ids: &[i64]) {
    let backend = db.get_database_backend();
    for &id in ids {
        let mut insert = Query::insert();
        insert
            .into_table(Alias::new("audit_logs"))
            .columns(LEGACY_COLUMNS.map(Alias::new));
        insert.values_panic([
            id.into(),
            Ord::max(id, 0).into(),
            format!("legacy.{id}").into(),
            "test".into(),
            Some(id).into(),
            Some(format!("name {id}")).into(),
            Option::<String>::None.into(),
            Some("127.0.0.1".to_owned()).into(),
            Option::<String>::None.into(),
            at(id, 123).into(),
        ]);
        let mut statement = backend.build(&insert);
        if backend == DatabaseBackend::MySql {
            let mode: String = db
                .query_one_raw(Statement::from_string(backend, "SELECT @@SESSION.sql_mode"))
                .await
                .expect("sql_mode")
                .and_then(|row| row.try_get_by_index::<String>(0).ok())
                .unwrap_or_default();
            let mode = if mode.is_empty() {
                "NO_AUTO_VALUE_ON_ZERO".to_owned()
            } else {
                format!("{mode},NO_AUTO_VALUE_ON_ZERO")
            };
            statement.sql = statement.sql.replacen(
                "INSERT ",
                &format!("INSERT /*+ SET_VAR(sql_mode = '{mode}') */ "),
                1,
            );
        }
        db.execute_raw(statement).await.expect("seed legacy row");
    }
}

/// Every row of `table` as text, ordered by id, for exact comparisons.
async fn rows(db: &DatabaseConnection, table: &str) -> Vec<Vec<Option<String>>> {
    let backend = db.get_database_backend();
    let (quote, text) = match backend {
        DatabaseBackend::MySql => ('`', "CHAR"),
        _ => ('"', "TEXT"),
    };
    let select = LEGACY_COLUMNS
        .iter()
        .map(|column| format!("CAST({quote}{column}{quote} AS {text})"))
        .collect::<Vec<_>>()
        .join(", ");
    db.query_all_raw(Statement::from_string(
        backend,
        format!("SELECT {select} FROM {table} ORDER BY {quote}id{quote}"),
    ))
    .await
    .expect("rows")
    .iter()
    .map(|row| {
        (0..LEGACY_COLUMNS.len())
            .map(|index| row.try_get_by_index::<Option<String>>(index).expect("text"))
            .collect()
    })
    .collect()
}

async fn ids(db: &DatabaseConnection, table: &str) -> Vec<i64> {
    let mut ids: Vec<i64> = rows(db, table)
        .await
        .into_iter()
        .map(|row| {
            row[0]
                .as_deref()
                .and_then(|id| id.parse().ok())
                .expect("id")
        })
        .collect();
    ids.sort_unstable();
    ids
}

/// A fresh install: the legacy migration creates an empty table, the import drops it.
async fn adoption_on_a_fresh_install(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let ready = adopt(&database.db).await.expect("fresh install");
    assert!(!has_table(&database.db, "audit_logs").await);
    let store = AuditLogStore::connect(&ready).expect("store");
    assert_eq!(
        store
            .create(request("first", Utc::now()))
            .await
            .expect("write")
            .id,
        1
    );
    database.cleanup().await;
}

/// An upgrade moves every row unchanged with its id, drops the legacy table, and new rows get
/// ids past the imported ones; a rerun changes nothing.
async fn adoption_moves_rows_and_ids(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    PreAdoption::up(db, None).await.expect("legacy schema");
    seed_legacy(db, &[3, 40]).await;
    let before = rows(db, "audit_logs").await;
    let store = AuditLogStore::connect(&adopt(db).await.expect("adopt")).expect("store");
    assert_eq!(rows(db, TABLE).await, before, "every row moved unchanged");
    assert!(!has_table(db, "audit_logs").await);
    let next = store
        .create(request("after.import", Utc::now()))
        .await
        .expect("new row")
        .id;
    assert!(next > 40, "{next}");
    let after = rows(db, TABLE).await;
    adopt(db).await.expect("rerun");
    assert_eq!(rows(db, TABLE).await, after, "a rerun changes nothing");
    database.cleanup().await;
}

/// Imported ids that leave no positive maximum (only ids below 1) still let new rows insert:
/// the `PostgreSQL` sequence restarts at 1.
async fn ids_below_one_restart_the_sequence(backend: Backend) {
    for seeded in [&[-1_i64][..], &[-5, 0][..]] {
        let database = TestDatabase::new(backend).await;
        let db = &database.db;
        PreAdoption::up(db, None).await.expect("legacy schema");
        seed_legacy(db, seeded).await;
        assert_eq!(ids(db, "audit_logs").await, seeded, "{seeded:?} seeded");
        let store = AuditLogStore::connect(&adopt(db).await.expect("adopt")).expect("store");
        assert_eq!(
            ids(db, TABLE).await,
            seeded,
            "{seeded:?} imported unchanged"
        );
        let next = store
            .create(request("after.import", Utc::now()))
            .await
            .expect("new row")
            .id;
        assert!(next >= 1, "{seeded:?}: next id {next}");
        if db.get_database_backend() == DatabaseBackend::Postgres {
            assert_eq!(next, 1, "{seeded:?}");
        }
        database.cleanup().await;
    }
}

/// A legacy table with a column the import would drop is refused before anything changes (on
/// `PostgreSQL` also a column differing from an expected one only in case); fixing it and
/// rerunning adopts.
async fn an_unexpected_legacy_column_is_refused(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    PreAdoption::up(db, None).await.expect("legacy schema");
    seed_legacy(db, &[3, 40]).await;
    let mut extra = vec!["extra_note"];
    if backend_is_postgres(db) {
        // `PostgreSQL` keeps quoted names case-sensitive: `"ACTION"` is another column.
        extra.push("\"ACTION\"");
    }
    for column in extra {
        db.execute_unprepared(&format!(
            "ALTER TABLE audit_logs ADD COLUMN {column} VARCHAR(16)"
        ))
        .await
        .expect("extra column");
        let before = rows(db, "audit_logs").await;
        let error = adopt(db).await.expect_err("unexpected column");
        assert!(
            matches!(&error, ForgeMigrationsError::ProductMigrations(_))
                && error.to_string().contains(column.trim_matches('"')),
            "{error}"
        );
        assert_eq!(rows(db, "audit_logs").await, before, "the source is kept");
        assert!(
            !has_table(db, TABLE).await || count_rows(db, TABLE).await == 0,
            "nothing imported"
        );
        db.execute_unprepared(&format!("ALTER TABLE audit_logs DROP COLUMN {column}"))
            .await
            .expect("drop extra column");
    }
    adopt(db).await.expect("adopt after the fix");
    assert_eq!(count_rows(db, TABLE).await, 2);
    database.cleanup().await;
}

fn backend_is_postgres(db: &DatabaseConnection) -> bool {
    db.get_database_backend() == DatabaseBackend::Postgres
}

/// An import interrupted after its copy resumes by only dropping; an already imported row that
/// differs is a conflict; naming the Forge table as the source is refused.
async fn an_interrupted_import_resumes(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    PreAdoption::up(db, None).await.expect("legacy schema");
    seed_legacy(db, &[3, 40]).await;
    run_product_migrations::<PreAdoption>(db, ForgeMigrations::new().extend(migrations()), &lock())
        .await
        .expect("forge table");
    let manager = SchemaManager::new(db);
    db.execute_unprepared(&format!(
        "INSERT INTO {TABLE} SELECT * FROM audit_logs WHERE id = 3"
    ))
    .await
    .expect("half copied");
    db.execute_unprepared(&format!(
        "UPDATE {TABLE} SET action = 'changed' WHERE id = 3"
    ))
    .await
    .expect("diverge");
    let error = legacy::import()
        .run(&manager)
        .await
        .expect_err("diverged row");
    assert!(
        matches!(
            &error,
            LegacyImportError::Conflicts { key, rows: 1, .. } if key == &vec!["id".to_owned()]
        ),
        "{error}"
    );
    db.execute_unprepared(&format!(
        "UPDATE {TABLE} SET action = 'legacy.3' WHERE id = 3"
    ))
    .await
    .expect("restore");
    for result in [
        legacy::import().from_table(TABLE).run(&manager).await,
        legacy::import().from_table(TABLE).discard(&manager).await,
    ] {
        assert!(matches!(result, Err(LegacyImportError::SameTable { .. })));
    }
    assert!(has_table(db, TABLE).await);
    assert_eq!(
        legacy::import().run(&manager).await.expect("resume"),
        LegacyImportOutcome::Imported {
            inserted: 1,
            already_present: 1
        }
    );
    assert_eq!(
        legacy::import().run(&manager).await.expect("again"),
        LegacyImportOutcome::NoLegacyTable
    );
    let renamed = legacy::import().from_table("product_audit");
    assert_eq!(renamed.source(), "product_audit");
    assert_eq!(renamed.target(), TABLE);
    database.cleanup().await;
}

/// `details` is limited to 65,535 bytes (`MySQL`'s `TEXT`) on every backend: exactly the limit
/// is stored and read back whole, one byte more is `InvalidEntry` before any write. `MySQL` runs
/// in strict mode, so an oversized value could not be truncated silently either.
async fn details_are_limited_on_every_backend(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    if database.backend() == DatabaseBackend::MySql {
        let mode: String = database
            .db
            .query_one_raw(Statement::from_string(
                DatabaseBackend::MySql,
                "SELECT @@SESSION.sql_mode",
            ))
            .await
            .expect("sql_mode")
            .and_then(|row| row.try_get_by_index::<String>(0).ok())
            .unwrap_or_default();
        assert!(mode.contains("STRICT_TRANS_TABLES"), "{mode}");
    }
    let at_limit = store
        .create(AuditLogCreate {
            details: Some("d".repeat(65_535)),
            ..request("details.limit", Utc::now())
        })
        .await
        .expect("exactly 65,535 bytes");
    let read = store
        .find_with_filters_cursor(AuditLogQuery {
            action: Some("details.limit"),
            ..query(1)
        })
        .await
        .expect("read");
    assert_eq!(read.items, std::slice::from_ref(&at_limit));
    assert_eq!(at_limit.details.map(|details| details.len()), Some(65_535));

    let error = store
        .create(AuditLogCreate {
            details: Some("d".repeat(65_536)),
            ..request("details.over", Utc::now())
        })
        .await
        .map(|entry| entry.id)
        .expect_err("one byte over is refused, never stored");
    assert!(
        matches!(
            error,
            AuditLogStoreError::InvalidEntry {
                field: AuditLogField::Details,
                problem: AuditLogFieldProblem::TooLong { max_bytes: 65_535 }
            }
        ),
        "{error:?}"
    );
    assert_eq!(count_rows(&database.db, TABLE).await, 1, "nothing written");
    database.cleanup().await;
}

/// A string field and how to set it.
type StringField = (AuditLogField, fn(&mut AuditLogCreate, String));

/// A NUL at the start, middle or end of any stored string is `InvalidEntry { field, ContainsNul }`
/// on every backend (`PostgreSQL` cannot store it, so all three refuse it the same way), alone or
/// inside a batch, and nothing is written.
async fn a_nul_in_any_string_is_refused_on_every_backend(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let fields: [StringField; 6] = [
        (AuditLogField::Action, |r, v| r.action = v),
        (AuditLogField::EntityType, |r, v| r.entity_type = v),
        (AuditLogField::EntityName, |r, v| r.entity_name = Some(v)),
        (AuditLogField::Details, |r, v| r.details = Some(v)),
        (AuditLogField::IpAddress, |r, v| r.ip_address = Some(v)),
        (AuditLogField::UserAgent, |r, v| r.user_agent = Some(v)),
    ];
    for (field, set) in fields {
        for value in ["\0ab", "a\0b", "ab\0"] {
            let mut record = request("nul", Utc::now());
            set(&mut record, value.to_owned());
            let error = store
                .create(record.clone())
                .await
                .map(|entry| entry.id)
                .expect_err("a NUL is refused");
            assert!(
                matches!(
                    error,
                    AuditLogStoreError::InvalidEntry { field: f, problem: AuditLogFieldProblem::ContainsNul }
                        if f == field
                ),
                "{field:?} {value:?}: {error:?}"
            );
            let error = store
                .create_many(vec![request("valid", Utc::now()), record])
                .await
                .expect_err("one NUL refuses the batch");
            assert!(
                matches!(
                    error,
                    AuditLogStoreError::InvalidEntry { field: f, problem: AuditLogFieldProblem::ContainsNul }
                        if f == field
                ),
                "{field:?} {value:?}: {error:?}"
            );
        }
    }
    assert_eq!(count_rows(&database.db, TABLE).await, 0, "nothing written");
    database.cleanup().await;
}

/// `created_at` at both ends of the range every backend stores round-trips exactly; one
/// microsecond outside either end is `InvalidEntry { CreatedAt, OutOfRange }` and nothing is written.
async fn created_at_is_limited_on_every_backend(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let min = utc("1000-01-01T00:00:00Z");
    let max = utc("9999-12-31T23:59:59.999999Z");
    for created_at in [min, max] {
        let entry = store
            .create(request("range.edge", created_at))
            .await
            .expect("an edge of the range is stored");
        assert_eq!(entry.created_at, created_at);
    }
    let read = store
        .find_with_filters_cursor(AuditLogQuery {
            action: Some("range.edge"),
            ..query(10)
        })
        .await
        .expect("read");
    let stored: Vec<_> = read.items.iter().map(|item| item.created_at).collect();
    assert_eq!(stored, [max, min], "read back exactly, newest first");

    let one = Duration::microseconds(1);
    for created_at in [min - one, max + one] {
        let error = store
            .create(request("range.out", created_at))
            .await
            .map(|entry| entry.id)
            .expect_err("outside the range");
        assert!(
            matches!(
                error,
                AuditLogStoreError::InvalidEntry {
                    field: AuditLogField::CreatedAt,
                    problem: AuditLogFieldProblem::OutOfRange
                }
            ),
            "{created_at}: {error:?}"
        );
    }
    assert_eq!(
        count_rows(&database.db, TABLE).await,
        2,
        "nothing outside was written"
    );
    database.cleanup().await;
}

// --- Returned entries -------------------------------------------------------------------------

/// Every entry `create` and `create_in` return equals a fresh read of its row, field by field, on
/// every backend: `created_at` is truncated to microseconds the same way everywhere, including
/// before 1970 and 2000 (where `PostgreSQL`'s wire format counts from) and at both ends of the
/// range. `create_many` stores the same truncated values.
async fn returned_entries_equal_a_fresh_read(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let sub_micro = Duration::nanoseconds(999);
    let cases = [
        (at(0, 1) + sub_micro, at(0, 1)),
        (
            utc("1999-12-31T23:59:59.999999999Z"),
            utc("1999-12-31T23:59:59.999999Z"),
        ),
        (
            utc("1969-12-31T23:59:59.000000001Z"),
            utc("1969-12-31T23:59:59Z"),
        ),
        (
            utc("1000-01-01T00:00:00.000000999Z"),
            utc("1000-01-01T00:00:00Z"),
        ),
        (
            utc("9999-12-31T23:59:59.999999999Z"),
            utc("9999-12-31T23:59:59.999999Z"),
        ),
    ];
    let mut returned = Vec::new();
    for (created_at, stored) in cases {
        let entry = store
            .create(request("returned", created_at))
            .await
            .expect("create");
        assert_eq!(
            entry.created_at, stored,
            "{created_at} truncates to {stored}"
        );
        returned.push(entry);
    }
    let txn = transaction::begin(&database.db).await.expect("begin");
    let in_txn = store
        .create_in(&txn, request("returned", at(5, 7) + sub_micro))
        .await
        .expect("create in the transaction");
    transaction::commit(txn).await.expect("commit");
    assert_eq!(in_txn.created_at, at(5, 7));
    returned.push(in_txn);

    // A fresh read, on a connection the creates never used.
    let reader = database.second_connection().await;
    let fresh_store = AuditLogStore::connect(
        &SchemaPreflight::new(&reader)
            .require::<AuditLogStore>()
            .run()
            .await
            .expect("preflight"),
    )
    .expect("reader store");
    let mut fresh = fresh_store
        .find_with_filters_cursor(AuditLogQuery {
            action: Some("returned"),
            ..query(10)
        })
        .await
        .expect("read")
        .items;
    fresh.sort_by_key(|entry| entry.id);
    assert_eq!(fresh, returned, "the returned entries are the stored rows");

    store
        .create_many(vec![
            request("many", at(9, 3) + sub_micro),
            request("many", utc("1969-12-31T23:59:59.000000001Z")),
        ])
        .await
        .expect("create many");
    let many: Vec<DateTime<Utc>> = fresh_store
        .find_with_filters_cursor(AuditLogQuery {
            action: Some("many"),
            ..query(10)
        })
        .await
        .expect("read many")
        .items
        .iter()
        .map(|entry| entry.created_at)
        .collect();
    assert_eq!(many, [at(9, 3), utc("1969-12-31T23:59:59Z")]);
    reader.close().await.expect("close");
    database.cleanup().await;
}

/// A failure after the insert cannot fail `create`, so a retry cannot store the row twice (#211).
/// The create is paused right after its insert (`audit_log_create.after_insert`) while another
/// connection locks every reader out of the table: from then on, any statement on the store's
/// connection fails with a retryable lock timeout, the failure that `ActiveModel::insert`'s
/// read-back on `MySQL` turned a stored row into. The create still returns its entry, exactly one
/// row exists, and a fresh read equals the entry.
async fn a_failure_after_the_insert_cannot_fail_the_create(backend: Backend) {
    use aster_forge_db::interleave::Scenario;

    let database = TestDatabase::new(backend).await;
    migrate_audit(&database.db).await.expect("migrate");
    // The store gets one connection whose lock waits end quickly, the locker another.
    let store_db = database.second_connection().await;
    store_db
        .execute_unprepared(match backend {
            Backend::Sqlite => "PRAGMA busy_timeout = 50",
            #[cfg(feature = "database-container-tests")]
            Backend::Postgres => "SET lock_timeout = '50ms'",
            #[cfg(feature = "database-container-tests")]
            Backend::MySql => "SET SESSION lock_wait_timeout = 1",
        })
        .await
        .expect("short lock waits");
    let store = AuditLogStore::connect(
        &SchemaPreflight::new(&store_db)
            .require::<AuditLogStore>()
            .run()
            .await
            .expect("preflight"),
    )
    .expect("store");
    let locker = database.second_connection().await;

    let scenario = Scenario::new();
    let after_insert = scenario.arm("audit_log_create.after_insert").expect("arm");
    let writer = store.clone();
    let create = scenario.spawn("create", async move {
        writer.create(request("once", at(30, 0))).await
    });
    let paused = after_insert
        .reached()
        .await
        .expect("paused after the insert");
    let (lock, unlock): (&[&str], &str) = match backend {
        // In the default rollback journal an exclusive lock keeps every reader out.
        Backend::Sqlite => (&["BEGIN EXCLUSIVE"], "ROLLBACK"),
        #[cfg(feature = "database-container-tests")]
        Backend::Postgres => (
            &[
                "BEGIN",
                "LOCK TABLE aster_forge_audit_logs IN ACCESS EXCLUSIVE MODE",
            ],
            "ROLLBACK",
        ),
        #[cfg(feature = "database-container-tests")]
        Backend::MySql => (
            &["LOCK TABLES aster_forge_audit_logs WRITE"],
            "UNLOCK TABLES",
        ),
    };
    for statement in lock {
        locker
            .execute_unprepared(statement)
            .await
            .expect("lock readers out");
    }
    paused.release();
    let created = create.join().await.expect("create task");

    // The lock is real: a statement on the store's connection now fails with the retryable
    // error a read-back would have surfaced.
    let blocked = store
        .count_created_between(at(0, 0), at(60, 0))
        .await
        .expect_err("readers are locked out");
    let AuditLogStoreError::Database(blocked) = blocked else {
        panic!("expected a database error, got {blocked:?}");
    };
    assert_eq!(
        blocked.database_error_kind(),
        Some(DatabaseErrorKind::LockTimeout)
    );
    assert!(blocked.is_retryable());
    locker.execute_unprepared(unlock).await.expect("unlock");

    let entry = created.unwrap_or_else(|error| {
        panic!("the stored row was reported as failed: {error:?}");
    });
    assert_eq!(count_rows(&database.db, TABLE).await, 1, "exactly one row");
    let fresh = store
        .find_with_filters_cursor(query(10))
        .await
        .expect("read")
        .items;
    assert_eq!(fresh, [entry], "the entry is the stored row");
    locker.close().await.expect("close locker");
    store_db.close().await.expect("close store connection");
    database.cleanup().await;
}

// --- Snapshot ---------------------------------------------------------------------------------

/// The total and the page come from one snapshot. The cursor query is paused between its count
/// and its page read (`audit_log_cursor.after_count`) while another connection commits a newer
/// matching row; the row is then in neither, and `has_more` agrees with the total. Without the
/// snapshot the page would show the row the total did not count, and claim another page.
async fn the_total_and_the_page_share_one_snapshot(backend: Backend) {
    use aster_forge_db::interleave::Scenario;

    let database = TestDatabase::new(backend).await;
    if backend_is_sqlite(&database.db) {
        // A WAL reader keeps its snapshot while another connection commits.
        database
            .db
            .execute_unprepared("PRAGMA journal_mode=WAL")
            .await
            .expect("wal");
    }
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let seeded: Vec<AuditLogCreate> = (0..3).map(|i| request("snap", at(i, 0))).collect();
    store.create_many(seeded).await.expect("seed");

    let scenario = Scenario::new();
    let after_count = scenario.arm("audit_log_cursor.after_count").expect("arm");
    let reader = store.clone();
    let page = scenario.spawn("page", async move {
        reader
            .find_with_filters_cursor(AuditLogQuery {
                action: Some("snap"),
                ..query(3)
            })
            .await
    });
    let paused = after_count.reached().await.expect("paused after the count");

    let writer = database.second_connection().await;
    let concurrent = AuditLogStore::connect(
        &SchemaPreflight::new(&writer)
            .require::<AuditLogStore>()
            .run()
            .await
            .expect("preflight"),
    )
    .expect("second store")
    .create(request("snap", at(100, 0)))
    .await
    .expect("concurrent insert commits");
    paused.release();
    let slice = page.join().await.expect("page task").expect("page");

    let ids: Vec<i64> = slice.items.iter().map(|item| item.id).collect();
    assert_eq!(slice.total, 3, "the total predates the insert");
    assert!(
        !ids.contains(&concurrent.id),
        "{ids:?}: the page predates it too"
    );
    assert_eq!(ids.len(), 3);
    assert_eq!(
        slice.has_more,
        slice.total > <u64 as TryFrom<usize>>::try_from(ids.len()).expect("small"),
        "has_more agrees with the total"
    );
    assert!(!slice.has_more);
    // Afterwards both see the row.
    let after = store
        .find_with_filters_cursor(AuditLogQuery {
            action: Some("snap"),
            ..query(3)
        })
        .await
        .expect("after");
    assert_eq!(after.total, 4);
    assert_eq!(after.items[0].id, concurrent.id);
    assert!(after.has_more);
    writer.close().await.expect("close");
    database.cleanup().await;
}

fn backend_is_sqlite(db: &DatabaseConnection) -> bool {
    db.get_database_backend() == DatabaseBackend::Sqlite
}

// --- Driver errors ----------------------------------------------------------------------------

/// A failed insert keeps the driver's classification: on `PostgreSQL` a row written with an
/// explicit id leaves the identity sequence behind, so the next create collides on the key.
async fn driver_errors_keep_their_classification(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    let store = AuditLogStore::connect(&migrate_audit(db).await.expect("migrate")).expect("store");
    db.execute_unprepared(&format!(
        "INSERT INTO {TABLE} (id, user_id, action, entity_type, created_at) \
         VALUES (1, 0, 'explicit', 'test', '2026-01-01 00:00:00')"
    ))
    .await
    .expect("explicit id");
    let result = store.create(request("next", Utc::now())).await;
    if backend_is_postgres(db) {
        let error = result.expect_err("the sequence still hands out 1");
        let AuditLogStoreError::Database(error) = error else {
            panic!("expected a database error, got {error:?}");
        };
        assert_eq!(
            error.database_error_kind(),
            Some(DatabaseErrorKind::UniqueConstraint)
        );
    } else {
        assert_eq!(result.expect("next id").id, 2);
    }
    database.cleanup().await;
}

// --- Backends -----------------------------------------------------------------------------------

async fn contract(backend: Backend) {
    the_audit_set_makes_the_store_ready(backend).await;
    without_the_audit_set_the_table_is_missing(backend).await;
    a_dropped_column_fails_startup_with_that_column(backend).await;
    extending_audit_twice_is_refused(backend).await;
    unknown_audit_history_is_refused(backend).await;
    facade_round_trip(backend).await;
    counts_and_deletes_at_their_bounds(backend).await;
    cursor_pages_filter_and_clamp(backend).await;
    invalid_requests_write_nothing(backend).await;
    writes_follow_the_product_transaction(backend).await;
    adoption_on_a_fresh_install(backend).await;
    adoption_moves_rows_and_ids(backend).await;
    ids_below_one_restart_the_sequence(backend).await;
    an_unexpected_legacy_column_is_refused(backend).await;
    an_interrupted_import_resumes(backend).await;
    driver_errors_keep_their_classification(backend).await;
    the_total_and_the_page_share_one_snapshot(backend).await;
    details_are_limited_on_every_backend(backend).await;
    a_nul_in_any_string_is_refused_on_every_backend(backend).await;
    created_at_is_limited_on_every_backend(backend).await;
    returned_entries_equal_a_fresh_read(backend).await;
    a_failure_after_the_insert_cannot_fail_the_create(backend).await;
}

#[tokio::test]
async fn sqlite_audit_table() {
    contract(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_audit_table() {
    contract(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_audit_table() {
    contract(Backend::MySql).await;
}

/// The store's domain is the set's: the one constant.
#[test]
fn the_store_and_the_set_share_the_domain() {
    assert_eq!(<AuditLogStore as ForgeStore>::DOMAIN, DOMAIN);
    assert_eq!(migrations().domain(), &DOMAIN);
}

/// The release schema snapshot of the audit table (`schema/<backend>/aster_forge_audit_logs.sql`,
/// #169): it matches what the set creates, and released entries never change. Regenerate with
/// `ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1`.
async fn schema_snapshot(backend: Backend) {
    let current = TestDatabase::new(backend).await;
    let released = TestDatabase::new(backend).await;
    aster_forge_db_migration::test_support::assert_schema_snapshot(
        &current.db,
        &released.db,
        [migrations()],
        std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/schema")),
    )
    .await;
    current.cleanup().await;
    released.cleanup().await;
}

#[tokio::test]
async fn sqlite_schema_snapshot() {
    schema_snapshot(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_schema_snapshot() {
    schema_snapshot(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_schema_snapshot() {
    schema_snapshot(Backend::MySql).await;
}
