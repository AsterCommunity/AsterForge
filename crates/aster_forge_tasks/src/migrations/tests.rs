//! The migration set agrees with the entity: names, identifiers, and the migrated schema on every
//! backend (schema equals entity); the frozen legacy builders render the shipped SQL. These need
//! the crate-private entity, so they live here; the store and the startup contract are tested
//! through the public API in `tests/scheduled_task_table.rs`.

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use std::fmt::Write;

use aster_forge_db::schema::{ForgeStore, TableSpec};
use aster_forge_db_migration::testing::{
    EntityTable, assert_columns_compare_bytes, assert_forge_identifiers,
    assert_schema_equals_entities,
};
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use aster_forge_test::database::TestDatabase;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::queue::{m20261211_000001_tasks, m20261211_000002_task_lanes, names as task_names};
use super::{
    legacy, m20261204_000001_scheduled_tasks, m20261212_000001_scheduled_task_events, migrations,
    names,
};
use crate::queue::store::entity::{lane as lane_entity, task as task_entity};
use crate::scheduled::store::entity;
use crate::{ScheduledTaskDbStore, TaskStore};

/// Every scheduled-task column, in table order.
const SCHEDULED_COLUMNS: &[&str] = &[
    names::ID,
    names::NAMESPACE,
    names::NAME,
    names::DISPLAY_NAME,
    names::NEXT_RUN_AT,
    names::CLAIM_OWNER_ID,
    names::CLAIM_EXPIRES_AT,
    names::LAST_CLAIMED_AT,
    names::LAST_FINISHED_AT,
    names::CONSECUTIVE_FAILURES,
    names::FAILING_SINCE,
    names::LAST_ERROR_CODE,
    names::LAST_ERROR,
    names::LAST_WORKED_AT,
    names::LAST_SUMMARY,
    names::CREATED_AT,
    names::UPDATED_AT,
];

/// Every task column, in table order.
const TASK_COLUMNS: &[&str] = &[
    task_names::ID,
    task_names::NAMESPACE,
    task_names::KIND,
    task_names::STATUS,
    task_names::DISPLAY_NAME,
    task_names::TARGET,
    task_names::DEDUPE_KEY,
    task_names::SUBJECT,
    task_names::PAYLOAD_JSON,
    task_names::RESULT_JSON,
    task_names::STATE_JSON,
    task_names::STEPS_JSON,
    task_names::PROGRESS_CURRENT,
    task_names::PROGRESS_TOTAL,
    task_names::STATUS_TEXT,
    task_names::ATTEMPT_COUNT,
    task_names::NEXT_RUN_AT,
    task_names::PROCESSING_TOKEN,
    task_names::LEASE_EXPIRES_AT,
    task_names::LAST_HEARTBEAT_AT,
    task_names::PROCESSING_STARTED_AT,
    task_names::CLAIMED_BY,
    task_names::STARTED_AT,
    task_names::FINISHED_AT,
    task_names::ERROR_CODE,
    task_names::LAST_ERROR,
    task_names::FAILURE_RETRY,
    task_names::CREATED_AT,
    task_names::UPDATED_AT,
    task_names::QUARANTINED_AT,
    task_names::QUARANTINED_FOR,
];

/// Every scheduled task event column, in table order.
const EVENT_COLUMNS: &[&str] = &[
    names::EVENT_ID,
    names::EVENT_NAMESPACE,
    names::EVENT_TASK_NAME,
    names::EVENT,
    names::EVENT_STARTED_AT,
    names::EVENT_FINISHED_AT,
    names::EVENT_SUMMARY,
    names::EVENT_ERROR_CODE,
    names::EVENT_ERROR,
    names::EVENT_FAILURES,
];

/// Every lane column, in table order.
const LANE_COLUMNS: &[&str] = &[task_names::LANE_NAMESPACE, task_names::LANE];

/// The entity carries its names as literals; the frozen entries use [`names`]. They agree.
#[test]
fn the_entity_uses_the_migration_names() {
    let spec = TableSpec::of::<entity::Entity>();
    assert_eq!(spec.table(), names::TABLE);
    assert_eq!(
        spec.columns(),
        SCHEDULED_COLUMNS,
        "entity columns, in table order"
    );
    let events = TableSpec::of::<entity::event::Entity>();
    assert_eq!(events.table(), names::EVENTS_TABLE);
    assert_eq!(
        events.columns(),
        EVENT_COLUMNS,
        "event columns, in table order"
    );
    let tasks = TableSpec::of::<task_entity::Entity>();
    assert_eq!(tasks.table(), task_names::TABLE);
    assert_eq!(
        tasks.columns(),
        TASK_COLUMNS,
        "task columns, in table order"
    );
    let lanes = TableSpec::of::<lane_entity::Entity>();
    assert_eq!(lanes.table(), task_names::LANES_TABLE);
    assert_eq!(
        lanes.columns(),
        LANE_COLUMNS,
        "lane columns, in table order"
    );
}

/// The task entity's widths are the entry's: the validation and cutting the store does fit
/// exactly what the columns hold.
#[test]
fn the_task_columns_are_the_store_limits() {
    use sea_orm::{ColumnTrait, ColumnType, sea_query::StringLen};

    let width = |column: task_entity::Column| match column.def().get_column_type() {
        ColumnType::String(StringLen::N(width)) => *width,
        other => panic!("{column:?} is {other:?}"),
    };
    assert_eq!(
        width(task_entity::Column::Namespace),
        task_names::NAMESPACE_WIDTH
    );
    assert_eq!(
        <usize as TryFrom<u32>>::try_from(task_names::NAMESPACE_WIDTH).expect("width"),
        aster_forge_utils::reverse_dns::REVERSE_DNS_MAX_LEN
    );
    assert_eq!(width(task_entity::Column::Kind), task_names::NAME_WIDTH);
    assert_eq!(width(task_entity::Column::Target), task_names::KEY_WIDTH);
    assert_eq!(width(task_entity::Column::DedupeKey), task_names::KEY_WIDTH);
    assert_eq!(width(task_entity::Column::Subject), task_names::KEY_WIDTH);
    assert_eq!(
        width(task_entity::Column::DisplayName),
        task_names::DISPLAY_NAME_WIDTH
    );
    assert_eq!(
        width(task_entity::Column::StatusText),
        task_names::STATUS_TEXT_WIDTH
    );
    assert_eq!(
        width(task_entity::Column::ErrorCode),
        task_names::ERROR_CODE_WIDTH
    );
    assert_eq!(
        width(task_entity::Column::ClaimedBy),
        task_names::CLAIMED_BY_WIDTH
    );
    assert_eq!(
        width(task_entity::Column::ClaimedBy),
        <u32 as TryFrom<usize>>::try_from(
            aster_forge_utils::id::RuntimeId::generate().as_str().len()
        )
        .expect("width")
    );
}

/// The key columns are exactly as wide as the key's limits, so every valid key fits and the
/// schema-equals-entity tests tie the entry's widths to the same numbers.
/// A legacy import's database failure prints no driver text: not in `Display`, `Debug` or any
/// source (#261).
#[test]
fn import_database_errors_print_no_driver_text() {
    let error = legacy::ScheduledTaskImportError::from(sea_orm::DbErr::Custom(
        "driver says task secret-task-id".to_owned(),
    ));
    let mut shown = format!("{error:?}");
    let mut next: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    while let Some(error) = next {
        shown.push_str(&error.to_string());
        next = error.source();
    }
    assert!(!shown.contains("secret-task-id"), "{shown}");
}

#[test]
fn the_key_columns_are_the_key_limits() {
    use sea_orm::{ColumnTrait, ColumnType, sea_query::StringLen};

    let width = |column: entity::Column| match column.def().get_column_type() {
        ColumnType::String(StringLen::N(width)) => usize::try_from(*width).expect("width"),
        other => panic!("{column:?} is {other:?}"),
    };
    assert_eq!(
        width(entity::Column::TaskId),
        crate::SCHEDULED_TASK_ID_MAX_LEN
    );
    assert_eq!(
        width(entity::Column::Namespace),
        aster_forge_utils::reverse_dns::REVERSE_DNS_MAX_LEN
    );
    assert_eq!(
        width(entity::Column::TaskName),
        crate::SCHEDULED_TASK_NAME_MAX_LEN
    );
}

/// The set is the tasks domain's, declares exactly the store's tables, and its entry names are a
/// persistent contract: changing one breaks every database that recorded it.
#[test]
fn the_set_is_the_tasks_domain_with_its_entries() {
    let set = migrations();
    assert_eq!(set.domain(), &crate::DOMAIN);
    assert_eq!(set.domain().to_string(), "com.astercosm.forge.tasks");
    assert!(
        set.domain()
            .is_within(&aster_forge_utils::reverse_dns::ReverseDns::new(
                "com.astercosm.forge"
            ))
    );
    assert_eq!(
        <ScheduledTaskDbStore as ForgeStore>::DOMAIN,
        crate::DOMAIN,
        "the store and the set share one domain constant"
    );
    assert_eq!(
        m20261204_000001_scheduled_tasks::ENTRY.name(),
        "m20261204_000001_scheduled_tasks"
    );
    assert_eq!(
        m20261204_000001_scheduled_tasks::ENTRY.table(),
        names::TABLE
    );
    assert_eq!(
        <TaskStore as ForgeStore>::DOMAIN,
        crate::DOMAIN,
        "both stores share the domain"
    );
    assert_eq!(
        m20261211_000001_tasks::ENTRY.name(),
        "m20261211_000001_tasks"
    );
    assert_eq!(m20261211_000001_tasks::ENTRY.table(), task_names::TABLE);
    assert_eq!(
        m20261211_000002_task_lanes::ENTRY.name(),
        "m20261211_000002_task_lanes"
    );
    assert_eq!(
        m20261211_000002_task_lanes::ENTRY.table(),
        task_names::LANES_TABLE
    );
    assert_eq!(
        m20261212_000001_scheduled_task_events::ENTRY.name(),
        "m20261212_000001_scheduled_task_events"
    );
    assert_eq!(
        m20261212_000001_scheduled_task_events::ENTRY.table(),
        names::EVENTS_TABLE
    );
}

#[test]
fn every_identifier_fits_the_postgres_limit() {
    assert_forge_identifiers(&m20261204_000001_scheduled_tasks::ENTRY);
    assert_forge_identifiers(&m20261211_000001_tasks::ENTRY);
    assert_forge_identifiers(&m20261211_000002_task_lanes::ENTRY);
    assert_forge_identifiers(&m20261212_000001_scheduled_task_events::ENTRY);
}

/// One statement on every backend, as the golden file lists it.
fn render_all<S: SchemaStatementBuilder>(out: &mut String, name: &str, statement: &S) {
    use sea_orm_migration::sea_orm::sea_query::{
        MysqlQueryBuilder, PostgresQueryBuilder, SqliteQueryBuilder,
    };
    for (label, sql) in [
        ("postgres", statement.to_string(PostgresQueryBuilder)),
        ("mysql", statement.to_string(MysqlQueryBuilder)),
        ("sqlite", statement.to_string(SqliteQueryBuilder)),
    ] {
        writeln!(out, "-- {name} {label}\n{sql}").expect("write to a String");
    }
}

/// The frozen legacy builders render, byte for byte, the SQL products shipped migrations with.
#[test]
fn legacy_builders_render_exactly_the_shipped_sql() {
    use sea_orm_migration::sea_orm::sea_query::{
        MysqlQueryBuilder, PostgresQueryBuilder, SqliteQueryBuilder,
    };

    let mut rendered = String::new();
    for (label, sql) in [
        (
            "postgres",
            legacy::create_scheduled_tasks_table(DatabaseBackend::Postgres)
                .to_string(PostgresQueryBuilder),
        ),
        (
            "mysql",
            legacy::create_scheduled_tasks_table(DatabaseBackend::MySql)
                .to_string(MysqlQueryBuilder),
        ),
        (
            "sqlite",
            legacy::create_scheduled_tasks_table(DatabaseBackend::Sqlite)
                .to_string(SqliteQueryBuilder),
        ),
    ] {
        writeln!(rendered, "-- create_scheduled_tasks_table {label}\n{sql}")
            .expect("write to a String");
    }
    render_all(
        &mut rendered,
        "drop_scheduled_tasks_table",
        &legacy::drop_scheduled_tasks_table(),
    );
    render_all(
        &mut rendered,
        "create_scheduled_tasks_namespace_name_unique_index",
        &legacy::create_scheduled_tasks_namespace_name_unique_index(),
    );
    render_all(
        &mut rendered,
        "create_scheduled_tasks_next_run_index",
        &legacy::create_scheduled_tasks_next_run_index(),
    );
    assert_eq!(rendered, include_str!("legacy_schema.sql"));
    assert_eq!(legacy::SCHEDULED_TASKS_TABLE, "scheduled_tasks");
    assert_eq!(
        legacy::SCHEDULED_TASK_NEXT_RUN_INDEX,
        "idx_scheduled_tasks_next_run"
    );
    assert_eq!(
        legacy::SCHEDULED_TASK_NAMESPACE_NAME_UNIQUE_INDEX,
        "idx_scheduled_tasks_namespace_name_unique"
    );
    assert_eq!(legacy::import(&[]).target(), names::TABLE);
    assert_eq!(legacy::import(&[]).source(), legacy::SCHEDULED_TASKS_TABLE);
}

/// The table as the entity describes it, plus the indexes the entry creates.
fn scheduled_tasks_table() -> EntityTable {
    use names::{ID, NAME, NAMESPACE, NAMESPACE_NAME_UNIQUE_INDEX, NEXT_RUN_AT, NEXT_RUN_INDEX};
    EntityTable::of::<entity::Entity>()
        .unique_index(NAMESPACE_NAME_UNIQUE_INDEX, &[NAMESPACE, NAME])
        .index(NEXT_RUN_INDEX, &[NEXT_RUN_AT])
        .binary_key(ID)
        .binary_key(NAMESPACE)
        .binary_key(NAME)
        .binary_key(names::CLAIM_OWNER_ID)
}

/// The task table as the entity describes it, plus the indexes its entry creates.
fn tasks_table() -> EntityTable {
    use task_names::{
        CLAIMED_BY, DEDUPE_KEY, DEDUPE_UNIQUE_INDEX, DUE_INDEX, FAILURE_RETRY, FINISHED_AT,
        FINISHED_INDEX, ID, KIND, LEASE_EXPIRES_AT, LEASE_INDEX, NAMESPACE, NEXT_RUN_AT,
        QUARANTINED_AT, QUARANTINED_INDEX, STATUS, SUBJECT, SUBJECT_INDEX, TARGET, TARGET_INDEX,
    };
    EntityTable::of::<task_entity::Entity>()
        .index(DUE_INDEX, &[NAMESPACE, STATUS, NEXT_RUN_AT])
        .index(LEASE_INDEX, &[NAMESPACE, STATUS, LEASE_EXPIRES_AT])
        .index(TARGET_INDEX, &[NAMESPACE, KIND, TARGET, ID])
        .index(SUBJECT_INDEX, &[NAMESPACE, SUBJECT, ID])
        .index(FINISHED_INDEX, &[NAMESPACE, FINISHED_AT])
        .index(QUARANTINED_INDEX, &[NAMESPACE, QUARANTINED_AT])
        .unique_index(DEDUPE_UNIQUE_INDEX, &[NAMESPACE, DEDUPE_KEY])
        .binary_key(NAMESPACE)
        .binary_key(KIND)
        .binary_key(STATUS)
        .binary_key(TARGET)
        .binary_key(DEDUPE_KEY)
        .binary_key(SUBJECT)
        .binary_key(CLAIMED_BY)
        .binary_key(FAILURE_RETRY)
        .binary_key(task_names::QUARANTINED_FOR)
        .large_text(task_names::PAYLOAD_JSON)
        .large_text(task_names::RESULT_JSON)
        .large_text(task_names::STATE_JSON)
        .large_text(task_names::STEPS_JSON)
        .large_text(task_names::LAST_ERROR)
}

/// The event table as the entity describes it, plus the indexes its entry creates.
fn events_table() -> EntityTable {
    use names::{
        EVENT, EVENT_FINISHED_AT, EVENT_ID, EVENT_NAMESPACE, EVENT_TASK_NAME,
        EVENTS_FINISHED_INDEX, EVENTS_NAMESPACE_INDEX,
    };
    EntityTable::of::<entity::event::Entity>()
        .index(EVENTS_NAMESPACE_INDEX, &[EVENT_NAMESPACE, EVENT_ID])
        .index(EVENTS_FINISHED_INDEX, &[EVENT_NAMESPACE, EVENT_FINISHED_AT])
        .binary_key(EVENT_NAMESPACE)
        .binary_key(EVENT_TASK_NAME)
        .binary_key(EVENT)
}

/// The lane table as the entity describes it.
fn lanes_table() -> EntityTable {
    EntityTable::of::<lane_entity::Entity>()
        .binary_key(task_names::LANE_NAMESPACE)
        .binary_key(task_names::LANE)
}

/// A product without migrations of its own.
struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// Migrates `migrated` with the tasks set only and compares it with the entity built on
/// `expected`.
async fn schema_equals_entity(migrated: TestDatabase, expected: TestDatabase) {
    let (migrated_db, expected_db) = (migrated.connect().await, expected.connect().await);
    run_product_migrations::<NoProduct>(
        &migrated_db,
        ForgeMigrations::new().extend(migrations()),
        &MigrationLockOptions::new("aster-forge-tasks-schema-test"),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("tasks migrations");
    assert_schema_equals_entities(
        &migrated_db,
        &expected_db,
        ForgeMigrations::new(),
        [
            scheduled_tasks_table(),
            tasks_table(),
            lanes_table(),
            events_table(),
        ],
    )
    .await;
    assert_columns_compare_bytes(&migrated_db, names::TABLE, &[names::CLAIM_OWNER_ID]).await;
    migrated_db.close().await.expect("close");
    expected_db.close().await.expect("close");
    migrated.cleanup().await;
    expected.cleanup().await;
}

#[tokio::test]
async fn sqlite_schema_equals_entity() {
    schema_equals_entity(
        TestDatabase::sqlite("tasks-schema"),
        TestDatabase::sqlite("tasks-schema"),
    )
    .await;
}

#[cfg(feature = "database-container-tests")]
mod containers {
    use aster_forge_test::database::TestDatabase;
    use aster_forge_test::suite::TestContainerSuite;

    fn suite() -> TestContainerSuite {
        TestContainerSuite::new("aster-forge-tasks-schema")
    }

    #[tokio::test]
    async fn postgres_schema_equals_entity() {
        let suite = suite();
        super::schema_equals_entity(
            TestDatabase::postgres(&suite, "tasks_migrated").await,
            TestDatabase::postgres(&suite, "tasks_expected").await,
        )
        .await;
    }

    #[tokio::test]
    async fn mysql_schema_equals_entity() {
        let suite = suite();
        super::schema_equals_entity(
            TestDatabase::mysql(&suite, "tasks_migrated").await,
            TestDatabase::mysql(&suite, "tasks_expected").await,
        )
        .await;
    }
}
