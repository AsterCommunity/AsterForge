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
//! - **Idempotent creates** (#232): a retry with the same key and content finds the stored row,
//!   alone, in a batch, after a lost response and concurrently; a different content conflicts
//!   and writes nothing.
//! - **Adoption**: the legacy `audit_logs` table imported by `legacy::import()`, with derived
//!   `legacy:<id>` keys.

mod common;

use aster_forge_audit::{
    AuditLogBatchError, AuditLogBatchOutcome, AuditLogCreate, AuditLogCreateOutcome, AuditLogEntry,
    AuditLogField, AuditLogFieldProblem, AuditLogQuery, AuditLogStore, AuditLogStoreError, DOMAIN,
    legacy, migrations,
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
use aster_forge_utils::idempotency_key::IdempotencyKey;
use chrono::{DateTime, Duration, Utc};
use common::{Backend, NoProduct, TestDatabase, at, lock, migrate_audit};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use sea_orm_migration::prelude::*;

const TABLE: &str = "aster_forge_audit_logs";

/// A fresh idempotency key: every call records its own entry.
fn fresh_key() -> IdempotencyKey {
    IdempotencyKey::parse(&uuid::Uuid::new_v4().to_string()).expect("a UUID is a valid key")
}

fn key(value: &str) -> IdempotencyKey {
    IdempotencyKey::parse(value).expect("a valid key")
}

/// The entry of an outcome that must have created it.
trait Created {
    fn created(self) -> AuditLogEntry;
}

impl Created for AuditLogCreateOutcome {
    fn created(self) -> AuditLogEntry {
        match self {
            Self::Created(entry) => entry,
            Self::AlreadyPresent(entry) => {
                panic!("expected a new row, the key was taken by row {}", entry.id)
            }
        }
    }
}

fn request(action: &str, created_at: DateTime<Utc>) -> AuditLogCreate {
    AuditLogCreate {
        idempotency_key: fresh_key(),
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

async fn count_rows(db: &impl ConnectionTrait, table: &str) -> i64 {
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
        .expect("write")
        .created();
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
        idempotency_key: key(&long("full:", 191)),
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
        idempotency_key: key("s"),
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
        let entry = store
            .create(create.clone())
            .await
            .expect("create")
            .created();
        assert_eq!(
            AuditLogCreate {
                idempotency_key: entry.idempotency_key.clone(),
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
    assert_eq!(error.unconfirmed.len(), 2, "refused before any write");
    let error = error.error;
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

/// The `_in` variants commit and roll back with the product's transaction.
async fn writes_follow_the_product_transaction(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let txn = transaction::begin(&database.db).await.expect("begin");
    store
        .create_in(&txn, request("rolled_back", Utc::now()))
        .await
        .expect("write")
        .created();
    store
        .create_many_in(&txn, vec![request("rolled_back", Utc::now())])
        .await
        .expect("write many");
    transaction::rollback(txn).await.expect("rollback");
    assert_eq!(count_rows(&database.db, TABLE).await, 0);

    let txn = transaction::begin(&database.db).await.expect("begin");
    let entry = store
        .create_in(&txn, request("committed", Utc::now()))
        .await
        .expect("write")
        .created();
    store
        .create_many_in(
            &txn,
            vec![
                request("committed", Utc::now()),
                request("committed", Utc::now()),
            ],
        )
        .await
        .expect("write many");
    transaction::commit(txn).await.expect("commit");
    assert_eq!(count_rows(&database.db, TABLE).await, 3);
    assert_eq!(entry.action, "committed");
    database.cleanup().await;
}

// --- Idempotent creates (#232) ------------------------------------------------------------------

/// Every stored row, oldest id first, read fresh through the store.
async fn stored_entries(store: &AuditLogStore) -> Vec<AuditLogEntry> {
    let mut entries = store
        .find_with_filters_cursor(query(200))
        .await
        .expect("read")
        .items;
    entries.sort_by_key(|entry| entry.id);
    entries
}

/// The entries a batch reports stored.
fn batch_entries(outcome: AuditLogBatchOutcome) -> u64 {
    outcome.entries
}

/// A retry with the same key and content returns the stored row and writes nothing, on the
/// store's connection and in a product transaction, even when it is rebuilt later with another
/// `created_at`: the stored row keeps the first attempt's timestamp.
async fn the_same_request_twice_is_one_row(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let first = AuditLogCreate {
        idempotency_key: key("user.login:request-42"),
        ..request("user.login", at(10, 5))
    };
    let created = store.create(first.clone()).await.expect("create").created();
    assert_eq!(created.idempotency_key, key("user.login:request-42"));
    for created_at in [
        at(10, 5),
        at(10, 5) + Duration::microseconds(1),
        at(10, 5) - Duration::microseconds(1),
        at(600, 0),
    ] {
        let retry = AuditLogCreate {
            created_at,
            ..first.clone()
        };
        assert_eq!(
            store.create(retry.clone()).await.expect("retry"),
            AuditLogCreateOutcome::AlreadyPresent(created.clone()),
            "a retry at {created_at} is the same entry"
        );
        let txn = transaction::begin(&database.db).await.expect("begin");
        assert_eq!(
            store
                .create_in(&txn, retry)
                .await
                .expect("retry in a transaction"),
            AuditLogCreateOutcome::AlreadyPresent(created.clone())
        );
        transaction::commit(txn).await.expect("commit");
    }
    assert_eq!(stored_entries(&store).await, std::slice::from_ref(&created));
    assert_eq!(created.created_at, at(10, 5), "the first timestamp stays");
    database.cleanup().await;
}

/// The same request with any one content field changed, under a taken key, is refused as a
/// conflict naming no value, alone or in a batch, and nothing is written.
async fn a_different_request_under_a_taken_key_conflicts(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let first = AuditLogCreate {
        idempotency_key: key("team.invite:7"),
        ..request("team.invite", at(0, 0))
    };
    let created = store.create(first.clone()).await.expect("create").created();
    let changes: [fn(&mut AuditLogCreate); 12] = [
        |r| r.user_id = 43,
        |r| "team.invite.resent".clone_into(&mut r.action),
        |r| "team".clone_into(&mut r.entity_type),
        |r| r.entity_id = None,
        |r| r.entity_id = Some(8),
        |r| r.entity_name = None,
        |r| r.entity_name = Some(String::new()),
        |r| r.details = Some(r#"{"ok":false}"#.to_owned()),
        |r| r.details = None,
        |r| r.ip_address = Some("127.0.0.2".to_owned()),
        |r| r.user_agent = None,
        |r| r.user_agent = Some("Test".to_owned()),
    ];
    for (index, change) in changes.into_iter().enumerate() {
        let mut different = first.clone();
        change(&mut different);
        let error = store
            .create(different.clone())
            .await
            .map(AuditLogCreateOutcome::into_entry)
            .expect_err("a conflict");
        assert!(
            matches!(error, AuditLogStoreError::IdempotencyConflict),
            "change {index}: {error:?}"
        );
        assert_eq!(
            error.to_string(),
            "the audit log idempotency key is already used by a different request"
        );
        let error = store
            .create_many(vec![request("other", at(1, 0)), different])
            .await
            .expect_err("a conflict in a batch")
            .error;
        assert!(
            matches!(error, AuditLogStoreError::IdempotencyConflict),
            "change {index} in a batch: {error:?}"
        );
    }
    assert_eq!(
        stored_entries(&store).await,
        [created],
        "the stored row is unchanged, and no batch wrote its other request"
    );
    database.cleanup().await;
}

/// Keys compare byte for byte on every backend: `Key`, `key` and `KEY` are three rows, even
/// under `MySQL`, whose default collation would fold them together.
async fn keys_differing_in_case_are_distinct(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    for value in ["Key", "key", "KEY"] {
        store
            .create(AuditLogCreate {
                idempotency_key: key(value),
                ..request("case", at(0, 0))
            })
            .await
            .expect("create")
            .created();
    }
    let outcome = store
        .create_many(
            ["Batch", "batch"]
                .map(|value| AuditLogCreate {
                    idempotency_key: key(value),
                    ..request("case", at(0, 0))
                })
                .to_vec(),
        )
        .await
        .expect("batch");
    assert_eq!(batch_entries(outcome), 2);
    assert_eq!(count_rows(&database.db, TABLE).await, 5);
    database.cleanup().await;
}

/// The response to a create is lost after its insert ran: the create is cancelled at the pause
/// point right after the insert, so the caller never learns the outcome. Retrying the same
/// request returns the row the lost attempt stored, and there is exactly one.
async fn a_retry_after_a_lost_response_finds_the_row(backend: Backend) {
    use aster_forge_db::interleave::{InterleaveError, Scenario};

    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let entry = AuditLogCreate {
        idempotency_key: key("file.delete:request-9"),
        ..request("file.delete", at(3, 4))
    };
    let scenario = Scenario::new();
    let after_insert = scenario.arm("audit_log_create.after_insert").expect("arm");
    let (writer, lost) = (store.clone(), entry.clone());
    let create = scenario.spawn("create", async move { writer.create(lost).await });
    let paused = after_insert
        .reached()
        .await
        .expect("paused after the insert");
    create.abort();
    drop(paused);
    assert!(matches!(
        create.join().await,
        Err(InterleaveError::TaskCancelled { .. })
    ));
    after_insert.disarm();

    let AuditLogCreateOutcome::AlreadyPresent(found) =
        store.create(entry).await.expect("the retry")
    else {
        panic!("the retry recorded the entry a second time");
    };
    assert_eq!(count_rows(&database.db, TABLE).await, 1, "exactly one row");
    assert_eq!(stored_entries(&store).await, std::slice::from_ref(&found));
    assert_eq!(found.action, "file.delete");
    database.cleanup().await;
}

/// A retry inside a repeatable-read transaction whose snapshot predates the row (a plain count
/// in it still sees nothing after the other connection committed). The dialects differ, and both
/// are handled explicitly (`SQLite` has one writer: the other connection could not commit while
/// this transaction reads):
///
/// - `MySQL` (repeatable read by default, asserted): the insert finds the key taken, and the read
///   after the conflict is a locking read, which sees the latest committed row: `AlreadyPresent`
///   for one entry, the stored batch for a batch.
/// - `PostgreSQL` (repeatable read set explicitly): `INSERT ... ON CONFLICT DO NOTHING` against a
///   row the snapshot cannot see is a retryable serialization failure, for one entry and for a
///   batch (whose savepoint rolls back, leaving the transaction usable). The product reruns its
///   transaction, and the retry in a fresh snapshot finds the rows.
#[cfg(feature = "database-container-tests")]
async fn a_retry_in_an_older_snapshot(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let other = database.second_connection().await;
    let other_store = AuditLogStore::connect(
        &SchemaPreflight::new(&other)
            .require::<AuditLogStore>()
            .run()
            .await
            .expect("preflight"),
    )
    .expect("other store");
    let entry = AuditLogCreate {
        idempotency_key: key("snapshot:1"),
        ..request("snapshot", at(0, 0))
    };
    let entries = vec![
        AuditLogCreate {
            idempotency_key: key("snapshot:2"),
            ..request("snapshot", at(0, 0))
        },
        AuditLogCreate {
            idempotency_key: key("snapshot:3"),
            ..request("snapshot", at(0, 0))
        },
    ];
    let txn = repeatable_read(&database.db).await;
    // The first read starts the transaction's snapshot, before the rows exist.
    assert_eq!(count_rows(&txn, TABLE).await, 0);
    let created = other_store
        .create(entry.clone())
        .await
        .expect("create elsewhere")
        .created();
    other_store
        .create_many(entries.clone())
        .await
        .expect("batch elsewhere");
    assert_eq!(
        count_rows(&txn, TABLE).await,
        0,
        "the snapshot predates the rows"
    );
    match database.backend() {
        DatabaseBackend::MySql => {
            let outcome = store.create_in(&txn, entry).await.expect("the retry");
            let stored = store
                .create_many_in(&txn, entries)
                .await
                .expect("the batch retry");
            transaction::commit(txn).await.expect("commit");
            assert_eq!(outcome, AuditLogCreateOutcome::AlreadyPresent(created));
            assert_eq!(batch_entries(stored), 2);
        }
        DatabaseBackend::Postgres => {
            let serialization_failure = |error: AuditLogStoreError| {
                let AuditLogStoreError::Database(error) = error else {
                    panic!("expected a database error, got {error:?}");
                };
                assert_eq!(
                    error.database_error_kind(),
                    Some(DatabaseErrorKind::SerializationFailure)
                );
                assert!(error.is_retryable());
            };
            serialization_failure(
                store
                    .create_many_in(&txn, entries.clone())
                    .await
                    .expect_err("the batch in the old snapshot"),
            );
            // The batch's savepoint rolled back: the transaction still works.
            assert_eq!(count_rows(&txn, TABLE).await, 0);
            serialization_failure(
                store
                    .create_in(&txn, entry.clone())
                    .await
                    .map(AuditLogCreateOutcome::into_entry)
                    .expect_err("the retry in the old snapshot"),
            );
            transaction::rollback(txn).await.expect("rollback");
            // The product reruns its transaction: a fresh snapshot finds the rows.
            let txn = repeatable_read(&database.db).await;
            let outcome = store.create_in(&txn, entry).await.expect("the rerun");
            let stored = store
                .create_many_in(&txn, entries)
                .await
                .expect("the batch rerun");
            transaction::commit(txn).await.expect("commit");
            assert_eq!(outcome, AuditLogCreateOutcome::AlreadyPresent(created));
            assert_eq!(batch_entries(stored), 2);
        }
        other => panic!("no snapshot scenario for {other:?}"),
    }
    assert_eq!(count_rows(&database.db, TABLE).await, 3);
    other.close().await.expect("close");
    database.cleanup().await;
}

/// A savepoint rollback that fails is what `create_many_in` reports, not the batch's own error:
/// the batch conflicts with a stored row, and while it is paused before rolling back its
/// savepoint (`audit_log_batch.before_savepoint_rollback`), another connection terminates the
/// product transaction's connection. The caller gets the rollback's `Database` error, never an
/// `IdempotencyConflict` that would claim the product's transaction is still usable. (`SQLite`
/// has no way to end another connection's session.)
#[cfg(feature = "database-container-tests")]
async fn a_failed_savepoint_rollback_is_the_error(backend: Backend) {
    use aster_forge_db::interleave::Scenario;

    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let stored = AuditLogCreate {
        idempotency_key: key("savepoint:1"),
        ..request("savepoint", at(0, 0))
    };
    store
        .create(stored.clone())
        .await
        .expect("the stored row")
        .created();
    let conflicting = vec![
        request("savepoint", at(1, 0)),
        AuditLogCreate {
            details: Some("a different entry".to_owned()),
            ..stored
        },
    ];
    let product = database.second_connection().await;
    let txn = transaction::begin(&product).await.expect("begin");
    let session = match database.backend() {
        DatabaseBackend::Postgres => "SELECT CAST(pg_backend_pid() AS BIGINT)",
        DatabaseBackend::MySql => "SELECT CAST(CONNECTION_ID() AS SIGNED)",
        other => panic!("no session to end on {other:?}"),
    };
    let session: i64 = txn
        .query_one_raw(Statement::from_string(database.backend(), session))
        .await
        .expect("session id")
        .expect("row")
        .try_get_by_index(0)
        .expect("id");

    let scenario = Scenario::new();
    let before_rollback = scenario
        .arm("audit_log_batch.before_savepoint_rollback")
        .expect("arm");
    let writer = store.clone();
    let batch = scenario.spawn("batch", async move {
        writer.create_many_in(&txn, conflicting).await
    });
    let paused = before_rollback
        .reached()
        .await
        .expect("paused before the savepoint rollback");
    database
        .db
        .execute_unprepared(&match database.backend() {
            DatabaseBackend::Postgres => format!("SELECT pg_terminate_backend({session})"),
            _ => format!("KILL {session}"),
        })
        .await
        .expect("end the product's session");
    paused.release();
    let error = batch
        .join()
        .await
        .expect("batch task")
        .expect_err("the batch conflicted");
    assert!(
        matches!(error, AuditLogStoreError::Database(_)),
        "a failed savepoint rollback must be the error, got {error:?}"
    );
    assert_eq!(count_rows(&database.db, TABLE).await, 1, "nothing written");
    product.close().await.ok();
    database.cleanup().await;
}

/// A transaction at repeatable read: set explicitly on `PostgreSQL` (whose default is read
/// committed), asserted as `MySQL`'s default.
#[cfg(feature = "database-container-tests")]
async fn repeatable_read(db: &DatabaseConnection) -> sea_orm::DatabaseTransaction {
    let txn = transaction::begin(db).await.expect("begin");
    match db.get_database_backend() {
        DatabaseBackend::Postgres => {
            txn.execute_unprepared("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
                .await
                .expect("repeatable read");
        }
        DatabaseBackend::MySql => {
            let level: String = txn
                .query_one_raw(Statement::from_string(
                    DatabaseBackend::MySql,
                    "SELECT @@transaction_isolation",
                ))
                .await
                .expect("isolation level")
                .expect("row")
                .try_get_by_index(0)
                .expect("text");
            assert_eq!(level, "REPEATABLE-READ");
        }
        other => panic!("no snapshot scenario for {other:?}"),
    }
    txn
}

/// Concurrent creates of one request, each on its own connection: exactly one stores the row,
/// every other one returns it.
async fn concurrent_creates_of_one_request_store_one_row(backend: Backend) {
    const WRITERS: usize = 8;
    let database = TestDatabase::new(backend).await;
    migrate_audit(&database.db).await.expect("migrate");
    let entry = AuditLogCreate {
        idempotency_key: key("role.grant:request-3"),
        ..request("role.grant", at(0, 0))
    };
    let mut connections = Vec::new();
    for _ in 0..WRITERS {
        let connection = database.second_connection().await;
        let store = AuditLogStore::connect(
            &SchemaPreflight::new(&connection)
                .require::<AuditLogStore>()
                .run()
                .await
                .expect("preflight"),
        )
        .expect("store");
        connections.push((connection, store));
    }
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(WRITERS));
    let mut writers = Vec::new();
    for (_, store) in &connections {
        let (store, entry, start) = (store.clone(), entry.clone(), start.clone());
        writers.push(tokio::spawn(async move {
            start.wait().await;
            store.create(entry).await
        }));
    }
    let mut created = Vec::new();
    let mut present = Vec::new();
    for writer in writers {
        match writer.await.expect("writer task").expect("create") {
            AuditLogCreateOutcome::Created(entry) => created.push(entry),
            AuditLogCreateOutcome::AlreadyPresent(entry) => present.push(entry),
        }
    }
    assert_eq!(created.len(), 1, "exactly one writer stored the row");
    assert_eq!(present.len(), WRITERS - 1);
    assert!(present.iter().all(|entry| *entry == created[0]));
    assert_eq!(count_rows(&database.db, TABLE).await, 1);
    for (connection, _) in connections {
        connection.close().await.expect("close");
    }
    database.cleanup().await;
}

/// A batch retried after its response was lost creates nothing new, even rebuilt later; a batch
/// overlapping stored entries creates only the missing ones; a key repeated inside a batch with
/// the same content is one entry, stored with the first request's timestamp.
async fn a_retried_batch_creates_nothing_new(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let requests: Vec<AuditLogCreate> = (0..3)
        .map(|index| AuditLogCreate {
            idempotency_key: key(&format!("export:{index}")),
            entity_id: Some(index),
            ..request("export", at(index, 0))
        })
        .collect();
    let outcome = store.create_many(requests.clone()).await.expect("batch");
    assert_eq!(batch_entries(outcome), 3);
    let stored = stored_entries(&store).await;
    assert_eq!(stored.len(), 3);

    let rebuilt: Vec<AuditLogCreate> = requests
        .iter()
        .map(|entry| AuditLogCreate {
            created_at: at(900, 0),
            ..entry.clone()
        })
        .collect();
    let outcome = store.create_many(rebuilt.clone()).await.expect("the retry");
    assert_eq!(batch_entries(outcome), 3);
    assert_eq!(
        stored_entries(&store).await,
        stored,
        "the retry created nothing and changed nothing"
    );

    let txn = transaction::begin(&database.db).await.expect("begin");
    let outcome = store
        .create_many_in(&txn, rebuilt.clone())
        .await
        .expect("the retry in a transaction");
    assert_eq!(batch_entries(outcome), 3);
    transaction::commit(txn).await.expect("commit");
    assert_eq!(stored_entries(&store).await, stored);

    let new = AuditLogCreate {
        idempotency_key: key("export:3"),
        ..request("export", at(3, 0))
    };
    let repeated = AuditLogCreate {
        created_at: at(4, 0),
        ..new.clone()
    };
    let outcome = store
        .create_many(vec![
            rebuilt[0].clone(),
            new.clone(),
            repeated,
            rebuilt[2].clone(),
        ])
        .await
        .expect("an overlapping batch");
    assert_eq!(batch_entries(outcome), 3);
    let after = stored_entries(&store).await;
    assert_eq!(after.len(), 4, "only the missing entry was created");
    assert_eq!(&after[..3], stored.as_slice());
    assert_eq!(after[3].idempotency_key, new.idempotency_key);
    assert_eq!(
        after[3].created_at,
        at(3, 0),
        "the first request of the key"
    );
    database.cleanup().await;
}

/// A batch that conflicts, with a stored row or inside itself, writes nothing of the batch: on
/// the store's connection its transaction rolls back, and in a product transaction its
/// savepoint does, so the product's own writes stay and commit.
async fn a_conflicting_batch_writes_nothing(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let stored = AuditLogCreate {
        idempotency_key: key("payment.refund:1"),
        ..request("payment.refund", at(0, 0))
    };
    let first = store
        .create(stored.clone())
        .await
        .expect("create")
        .created();
    let taken = AuditLogCreate {
        details: Some(r#"{"amount":2}"#.to_owned()),
        ..stored
    };
    let repeated_differently = AuditLogCreate {
        idempotency_key: key("payment.refund:2"),
        ..request("payment.refund", at(1, 0))
    };
    let batches = [
        vec![
            request("new", at(2, 0)),
            taken.clone(),
            request("new", at(3, 0)),
        ],
        vec![
            request("new", at(2, 0)),
            repeated_differently.clone(),
            AuditLogCreate {
                user_id: 1,
                ..repeated_differently
            },
        ],
    ];
    let mut expected = vec![first];
    for (index, requests) in batches.into_iter().enumerate() {
        let failure = store
            .create_many(requests.clone())
            .await
            .expect_err("a conflict");
        assert_eq!(
            failure.unconfirmed, requests,
            "one chunk: nothing confirmed"
        );
        let error = failure.error;
        assert!(
            matches!(error, AuditLogStoreError::IdempotencyConflict),
            "batch {index}: {error:?}"
        );
        assert_eq!(stored_entries(&store).await, expected, "batch {index}");

        let txn = transaction::begin(&database.db).await.expect("begin");
        let product = store
            .create_in(&txn, request("product.write", at(5, 0)))
            .await
            .expect("the product's own entry")
            .created();
        let error = store
            .create_many_in(&txn, requests)
            .await
            .expect_err("a conflict in the product transaction");
        assert!(
            matches!(error, AuditLogStoreError::IdempotencyConflict),
            "batch {index}: {error:?}"
        );
        transaction::commit(txn).await.expect("the product commits");
        expected.push(product);
        assert_eq!(
            stored_entries(&store).await,
            expected,
            "batch {index}: only the product's entry committed"
        );
    }
    database.cleanup().await;
}

/// More requests than one statement can bind on any backend (6,000 rows of 12 columns, past
/// `PostgreSQL`'s and `MySQL`'s 65,535 values and twice past `SQLite`'s 32,766): small requests
/// like a writer's recovery queue.
fn above_every_bind_limit(prefix: &str) -> Vec<AuditLogCreate> {
    (0..6_000)
        .map(|index| AuditLogCreate {
            idempotency_key: key(&format!("{prefix}:{index}")),
            entity_id: Some(index),
            entity_name: None,
            details: None,
            user_agent: None,
            ..request("replay", at(index, 0))
        })
        .collect()
}

/// A batch above every backend's bind-parameter limit is stored whole, on the store's
/// connection (in chunks) and in a product transaction (in one savepoint), and a replay of it
/// creates nothing new.
async fn a_batch_above_the_bind_parameter_limit_is_stored(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let requests = above_every_bind_limit("replay");
    let outcome = store
        .create_many(requests.clone())
        .await
        .expect("a large batch");
    assert_eq!(batch_entries(outcome), 6_000);
    assert_eq!(count_rows(&database.db, TABLE).await, 6_000);
    let outcome = store.create_many(requests).await.expect("the replay");
    assert_eq!(batch_entries(outcome), 6_000);
    assert_eq!(count_rows(&database.db, TABLE).await, 6_000, "nothing new");

    let txn = transaction::begin(&database.db).await.expect("begin");
    let outcome = store
        .create_many_in(&txn, above_every_bind_limit("in-transaction"))
        .await
        .expect("a large batch in a transaction");
    assert_eq!(batch_entries(outcome), 6_000);
    transaction::commit(txn).await.expect("commit");
    assert_eq!(count_rows(&database.db, TABLE).await, 12_000);
    database.cleanup().await;
}

/// A chunk that fails stops the batch but keeps every chunk committed before it: the error
/// names exactly the requests left unconfirmed, a suffix of the batch here, and writing them
/// again (without the conflicting one) completes it.
async fn a_failed_chunk_keeps_the_chunks_before_it(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let requests = above_every_bind_limit("progress");
    let last = requests.last().expect("a request").clone();
    store
        .create(AuditLogCreate {
            details: Some("a different entry".to_owned()),
            ..last.clone()
        })
        .await
        .expect("the key the last request needs")
        .created();
    let failure = store
        .create_many(requests.clone())
        .await
        .expect_err("the last chunk conflicts");
    assert!(
        matches!(failure.error, AuditLogStoreError::IdempotencyConflict),
        "{failure:?}"
    );
    let unconfirmed = failure.unconfirmed;
    let confirmed = requests.len() - unconfirmed.len();
    assert!(confirmed > 0, "the chunks before the conflict committed");
    assert_eq!(
        unconfirmed.as_slice(),
        &requests[confirmed..],
        "the unconfirmed requests are the failed chunk and everything after it"
    );
    assert_eq!(
        count_rows(&database.db, TABLE).await,
        <i64 as TryFrom<usize>>::try_from(confirmed + 1).expect("small"),
        "the confirmed chunks and the conflicting row, nothing of the failed chunk"
    );
    let retry: Vec<AuditLogCreate> = unconfirmed
        .into_iter()
        .filter(|request| request.idempotency_key != last.idempotency_key)
        .collect();
    store.create_many(retry).await.expect("the rest");
    assert_eq!(count_rows(&database.db, TABLE).await, 6_000);
    database.cleanup().await;
}

/// Concurrent batches of one set of requests, each on its own connection: each entry is stored
/// exactly once, and every call succeeds, at the latest when it retries. `MySQL` may resolve the
/// duplicate-key locks of overlapping batches with a deadlock; that error is retryable and a
/// retry of the batch is safe, which is what the writers here do.
async fn concurrent_batches_store_each_entry_once(backend: Backend) {
    const WRITERS: usize = 4;
    let database = TestDatabase::new(backend).await;
    migrate_audit(&database.db).await.expect("migrate");
    let requests: Vec<AuditLogCreate> = (0..5)
        .map(|index| AuditLogCreate {
            idempotency_key: key(&format!("import:{index}")),
            ..request("import", at(index, 0))
        })
        .collect();
    let mut connections = Vec::new();
    for _ in 0..WRITERS {
        let connection = database.second_connection().await;
        let store = AuditLogStore::connect(
            &SchemaPreflight::new(&connection)
                .require::<AuditLogStore>()
                .run()
                .await
                .expect("preflight"),
        )
        .expect("store");
        connections.push((connection, store));
    }
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(WRITERS));
    let mut writers = Vec::new();
    for (_, store) in &connections {
        let (store, requests, start) = (store.clone(), requests.clone(), start.clone());
        writers.push(tokio::spawn(async move {
            start.wait().await;
            let mut attempts = 0;
            loop {
                attempts += 1;
                match store.create_many(requests.clone()).await {
                    Err(AuditLogBatchError {
                        error: AuditLogStoreError::Database(error),
                        ..
                    }) if error.is_retryable() && attempts < 20 => {
                        assert_eq!(
                            error.database_error_kind(),
                            Some(DatabaseErrorKind::Deadlock),
                            "{error:?}"
                        );
                    }
                    result => break result,
                }
            }
        }));
    }
    for writer in writers {
        let outcome = writer.await.expect("writer task").expect("batch");
        assert_eq!(batch_entries(outcome), 5);
    }
    assert_eq!(count_rows(&database.db, TABLE).await, 5);
    for (connection, _) in connections {
        connection.close().await.expect("close");
    }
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
            .created()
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
    imported_rows_keep_their_requests(&store).await;
    let next = store
        .create(request("after.import", Utc::now()))
        .await
        .expect("new row")
        .created()
        .id;
    assert!(next > 40, "{next}");
    let after = rows(db, TABLE).await;
    adopt(db).await.expect("rerun");
    assert_eq!(rows(db, TABLE).await, after, "a rerun changes nothing");
    database.cleanup().await;
}

/// Imported rows carry the key `legacy:<id>` and the digest of the row's content as imported:
/// the same request under that key finds the row, whatever its `created_at`, and any other
/// request conflicts.
async fn imported_rows_keep_their_requests(store: &AuditLogStore) {
    let imported = stored_entries(store).await;
    assert_eq!(
        imported
            .iter()
            .map(|entry| (entry.id, entry.idempotency_key.clone()))
            .collect::<Vec<_>>(),
        [(3, key("legacy:3")), (40, key("legacy:40"))]
    );
    // The request `seed_legacy` wrote as row 3.
    let legacy_request = AuditLogCreate {
        idempotency_key: key("legacy:3"),
        user_id: 3,
        action: "legacy.3".to_owned(),
        entity_type: "test".to_owned(),
        entity_id: Some(3),
        entity_name: Some("name 3".to_owned()),
        details: None,
        ip_address: Some("127.0.0.1".to_owned()),
        user_agent: None,
        created_at: Utc::now(),
    };
    assert_eq!(
        store
            .create(legacy_request.clone())
            .await
            .expect("the imported request"),
        AuditLogCreateOutcome::AlreadyPresent(imported[0].clone())
    );
    assert!(matches!(
        store
            .create(AuditLogCreate {
                entity_name: Some("someone else".to_owned()),
                ..legacy_request
            })
            .await,
        Err(AuditLogStoreError::IdempotencyConflict)
    ));
    assert_eq!(stored_entries(store).await, imported, "nothing written");
}

/// A legacy row whose derived key `legacy:<id>` is already taken by a row the store created is
/// refused before anything is written: the legacy table stays as it was (no column added), the
/// Forge row is unchanged.
async fn adoption_refuses_a_taken_legacy_key(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    // The legacy schema and the Forge table, before the adoption migration runs.
    let store = AuditLogStore::connect(
        &run_product_migrations::<PreAdoption>(
            db,
            ForgeMigrations::new().extend(migrations()),
            &lock(),
        )
        .await
        .expect("pre-adoption"),
    )
    .expect("store");
    let taken = store
        .create(AuditLogCreate {
            idempotency_key: key("legacy:7"),
            ..request("product", at(0, 0))
        })
        .await
        .expect("a product row under the legacy key")
        .created();
    seed_legacy(db, &[7]).await;
    let before = rows(db, "audit_logs").await;
    // The import a product's adoption migration runs, called directly to see its typed error.
    let manager = SchemaManager::new(db);
    let error = legacy::import()
        .run(&manager)
        .await
        .expect_err("the taken key is refused");
    assert!(
        matches!(
            &error,
            LegacyImportError::Conflicts { key, rows: 1, .. }
                if key == &vec!["idempotency_key".to_owned()]
        ),
        "{error:?}"
    );
    assert!(has_table(db, "audit_logs").await, "the legacy table stays");
    assert_eq!(rows(db, "audit_logs").await, before, "its rows unchanged");
    for column in ["idempotency_key", "request_digest"] {
        assert!(
            !manager
                .has_column("audit_logs", column)
                .await
                .expect("column check"),
            "the legacy table is never altered: {column}"
        );
    }
    assert_eq!(stored_entries(&store).await, [taken]);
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
            .created()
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

/// A 32-byte `request_digest` literal for rows a test writes with SQL.
fn placeholder_digest(backend: DatabaseBackend) -> String {
    let hex = "00".repeat(32);
    match backend {
        DatabaseBackend::Postgres => format!("'\\x{hex}'::bytea"),
        _ => format!("X'{hex}'"),
    }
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
    // What the interrupted copy wrote: the legacy row with its derived key (the digest, never
    // compared for an imported row, is a placeholder here).
    let columns = LEGACY_COLUMNS.join(", ");
    db.execute_unprepared(&format!(
        "INSERT INTO {TABLE} ({columns}, idempotency_key, request_digest) \
         SELECT {columns}, 'legacy:3', {digest} FROM audit_logs WHERE id = 3",
        digest = placeholder_digest(db.get_database_backend()),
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
        .expect("exactly 65,535 bytes")
        .created();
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
        .map(AuditLogCreateOutcome::into_entry)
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
                .map(AuditLogCreateOutcome::into_entry)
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
                .expect_err("one NUL refuses the batch")
                .error;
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
            .expect("an edge of the range is stored")
            .created();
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
            .map(AuditLogCreateOutcome::into_entry)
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
            .expect("create")
            .created();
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
        .expect("create in the transaction")
        .created();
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

    let entry = created
        .unwrap_or_else(|error| {
            panic!("the stored row was reported as failed: {error:?}");
        })
        .created();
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
    .expect("concurrent insert commits")
    .created();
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
        "INSERT INTO {TABLE} (id, idempotency_key, request_digest, user_id, action, entity_type, \
         created_at) VALUES (1, 'explicit:1', {digest}, 0, 'explicit', 'test', \
         '2026-01-01 00:00:00')",
        digest = placeholder_digest(db.get_database_backend()),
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
        assert_eq!(result.expect("next id").created().id, 2);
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
    the_same_request_twice_is_one_row(backend).await;
    a_different_request_under_a_taken_key_conflicts(backend).await;
    keys_differing_in_case_are_distinct(backend).await;
    a_retry_after_a_lost_response_finds_the_row(backend).await;
    #[cfg(feature = "database-container-tests")]
    if !matches!(backend, Backend::Sqlite) {
        a_retry_in_an_older_snapshot(backend).await;
        a_failed_savepoint_rollback_is_the_error(backend).await;
    }
    concurrent_creates_of_one_request_store_one_row(backend).await;
    a_retried_batch_creates_nothing_new(backend).await;
    a_conflicting_batch_writes_nothing(backend).await;
    concurrent_batches_store_each_entry_once(backend).await;
    a_batch_above_the_bind_parameter_limit_is_stored(backend).await;
    a_failed_chunk_keeps_the_chunks_before_it(backend).await;
    adoption_on_a_fresh_install(backend).await;
    adoption_moves_rows_and_ids(backend).await;
    ids_below_one_restart_the_sequence(backend).await;
    an_unexpected_legacy_column_is_refused(backend).await;
    an_interrupted_import_resumes(backend).await;
    adoption_refuses_a_taken_legacy_key(backend).await;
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
