//! The migration set agrees with the entity: names, identifiers, and the migrated schema on every
//! backend (schema equals entity). These need the crate-private entity, so they live here; the
//! store and the startup contract are tested through the public API in `tests/audit_table.rs`.

use aster_forge_db::schema::{ForgeStore, TableSpec};
use aster_forge_db_migration::ddl::{binary_key_type, timestamp_type};
use aster_forge_db_migration::testing::{
    EntityTable, assert_forge_identifiers, assert_schema_equals_entities,
};
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use aster_forge_test::database::TestDatabase;
use sea_orm_migration::prelude::*;

use super::{m20261204_000001_audit_logs, migrations, names};
use crate::AuditLogStore;
use crate::store::entity;

/// Every column, in table order.
const COLUMNS: &[&str] = &[
    names::ID,
    names::IDEMPOTENCY_KEY,
    names::REQUEST_DIGEST,
    names::USER_ID,
    names::ACTION,
    names::ENTITY_TYPE,
    names::ENTITY_ID,
    names::ENTITY_NAME,
    names::DETAILS,
    names::IP_ADDRESS,
    names::USER_AGENT,
    names::TRUNCATED,
    names::CREATED_AT,
];

/// The entity carries its names as literals; the frozen entries use [`names`]. They agree.
#[test]
fn the_entity_uses_the_migration_names() {
    let spec = TableSpec::of::<entity::Entity>();
    assert_eq!(spec.table(), names::TABLE);
    assert_eq!(spec.columns(), COLUMNS, "entity columns, in table order");
}

/// The limits admission checks are the migration's column definitions, on every backend: every
/// `VARCHAR` column has its limit in characters, and `details` is the `TEXT` the byte limit is
/// for. A column added or resized without its limit fails here.
#[test]
fn admission_limits_are_the_column_definitions() {
    use crate::store::{
        AUDIT_LOG_ACTION_MAX_CHARACTERS, AUDIT_LOG_ENTITY_NAME_MAX_CHARACTERS,
        AUDIT_LOG_ENTITY_TYPE_MAX_CHARACTERS, AUDIT_LOG_IP_ADDRESS_MAX_CHARACTERS,
        AUDIT_LOG_TRUNCATED_MAX_CHARACTERS, AUDIT_LOG_USER_AGENT_MAX_CHARACTERS,
    };
    use sea_orm_migration::sea_orm::DatabaseBackend;

    let limits = [
        (names::ACTION, AUDIT_LOG_ACTION_MAX_CHARACTERS),
        (names::ENTITY_TYPE, AUDIT_LOG_ENTITY_TYPE_MAX_CHARACTERS),
        (names::ENTITY_NAME, AUDIT_LOG_ENTITY_NAME_MAX_CHARACTERS),
        (names::IP_ADDRESS, AUDIT_LOG_IP_ADDRESS_MAX_CHARACTERS),
        (names::USER_AGENT, AUDIT_LOG_USER_AGENT_MAX_CHARACTERS),
        (names::TRUNCATED, AUDIT_LOG_TRUNCATED_MAX_CHARACTERS),
    ];
    for backend in [
        DatabaseBackend::Sqlite,
        DatabaseBackend::Postgres,
        DatabaseBackend::MySql,
    ] {
        let table = m20261204_000001_audit_logs::create(backend);
        let mut strings = Vec::new();
        for column in table.get_columns() {
            let name = column.get_column_name();
            match column.get_column_type() {
                // The key's own type limits it; on `MySQL` and `PostgreSQL` it is a custom type.
                Some(ColumnType::String(StringLen::N(length)))
                    if name == names::IDEMPOTENCY_KEY =>
                {
                    let limit = aster_forge_utils::idempotency_key::IdempotencyKey::MAX_BYTES;
                    assert_eq!(usize::try_from(*length), Ok(limit), "{backend:?}");
                }
                Some(ColumnType::String(StringLen::N(length))) => {
                    strings.push((name, usize::try_from(*length).expect("a small length")));
                }
                // The compared columns are binary keys: a custom type on `MySQL` and `PostgreSQL`,
                // which must be the binary key of the admission limit.
                Some(custom @ ColumnType::Custom(_)) if name == names::IDEMPOTENCY_KEY => {
                    let limit = aster_forge_utils::idempotency_key::IdempotencyKey::MAX_BYTES;
                    let length = <u32 as std::convert::TryFrom<usize>>::try_from(limit)
                        .expect("a small limit");
                    assert_eq!(custom, &binary_key_type(backend, length), "{backend:?}");
                }
                // Any other custom type is a timestamp (`MySQL`'s `datetime(6)`); a custom-typed
                // column that is neither fails.
                Some(custom @ ColumnType::Custom(_)) => {
                    if let Some((_, limit)) = limits.iter().find(|(column, _)| *column == name) {
                        let length = <u32 as std::convert::TryFrom<usize>>::try_from(*limit)
                            .expect("a small limit");
                        assert_eq!(
                            custom,
                            &binary_key_type(backend, length),
                            "{backend:?} {name}: the binary key of its limit"
                        );
                        strings.push((name, *limit));
                    } else {
                        assert_eq!(
                            custom,
                            &timestamp_type(backend),
                            "{backend:?} {name}: a custom type without an admission limit"
                        );
                    }
                }
                Some(ColumnType::String(_)) => {
                    panic!("{backend:?} {name}: a string without a length")
                }
                Some(ColumnType::Text) => {
                    assert_eq!(name, names::DETAILS, "{backend:?}: the only TEXT column");
                }
                _ => {}
            }
        }
        let expected: Vec<(String, usize)> = limits
            .iter()
            .map(|(name, limit)| ((*name).to_owned(), *limit))
            .collect();
        assert_eq!(strings, expected, "{backend:?}");
    }
}

/// The set is the audit domain's, declares exactly the store's tables, and its entry names are
/// a persistent contract: changing one breaks every database that recorded it.
#[test]
fn the_set_is_the_audit_domain_with_its_entries() {
    let set = migrations();
    assert_eq!(set.domain(), &crate::DOMAIN);
    assert_eq!(set.domain().to_string(), "com.astercosm.forge.audit");
    assert!(
        set.domain()
            .is_within(&aster_forge_utils::reverse_dns::ReverseDns::new(
                "com.astercosm.forge"
            ))
    );
    assert_eq!(
        <AuditLogStore as ForgeStore>::DOMAIN,
        crate::DOMAIN,
        "the store and the set share one domain constant"
    );
    assert_eq!(
        m20261204_000001_audit_logs::ENTRY.name(),
        "m20261204_000001_audit_logs"
    );
    assert_eq!(m20261204_000001_audit_logs::ENTRY.table(), names::TABLE);
}

#[test]
fn every_identifier_fits_the_postgres_limit() {
    assert_forge_identifiers(&m20261204_000001_audit_logs::ENTRY);
}

/// The table as the entity describes it, plus the indexes the entry creates and the byte-wise
/// columns: the idempotency key, and the compared action and entity type.
fn audit_table() -> EntityTable {
    use names::{
        ACTION, ACTION_CREATED_ID_INDEX, ACTION_CREATED_USER_INDEX, ACTION_INDEX, CREATED_AT,
        CREATED_AT_INDEX, CREATED_ID_INDEX, ENTITY_TYPE, ENTITY_TYPE_CREATED_ID_INDEX, ID,
        IDEMPOTENCY_KEY, IDEMPOTENCY_KEY_INDEX, USER_CREATED_ID_INDEX, USER_ID, USER_ID_INDEX,
    };
    EntityTable::of::<entity::Entity>()
        .unique_index(IDEMPOTENCY_KEY_INDEX, &[IDEMPOTENCY_KEY])
        .binary_key(IDEMPOTENCY_KEY)
        .binary_key(ACTION)
        .binary_key(ENTITY_TYPE)
        .index(CREATED_AT_INDEX, &[CREATED_AT])
        .index(ACTION_INDEX, &[ACTION])
        .index(USER_ID_INDEX, &[USER_ID])
        .index(ACTION_CREATED_USER_INDEX, &[ACTION, CREATED_AT, USER_ID])
        .index(CREATED_ID_INDEX, &[CREATED_AT, ID])
        .index(USER_CREATED_ID_INDEX, &[USER_ID, CREATED_AT, ID])
        .index(ACTION_CREATED_ID_INDEX, &[ACTION, CREATED_AT, ID])
        .index(ENTITY_TYPE_CREATED_ID_INDEX, &[ENTITY_TYPE, CREATED_AT, ID])
}

/// A product without migrations of its own.
struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// Migrates `migrated` with the audit set only and compares it with the entity built on
/// `expected`.
async fn schema_equals_entity(migrated: TestDatabase, expected: TestDatabase) {
    let (migrated_db, expected_db) = (migrated.connect().await, expected.connect().await);
    run_product_migrations::<NoProduct>(
        &migrated_db,
        ForgeMigrations::new().extend(migrations()),
        &MigrationLockOptions::new("aster-forge-audit-schema-test"),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("audit migrations");
    assert_schema_equals_entities(
        &migrated_db,
        &expected_db,
        ForgeMigrations::new(),
        [audit_table()],
    )
    .await;
    migrated_db.close().await.expect("close");
    expected_db.close().await.expect("close");
    migrated.cleanup().await;
    expected.cleanup().await;
}

#[tokio::test]
async fn sqlite_schema_equals_entity() {
    schema_equals_entity(
        TestDatabase::sqlite("audit-schema"),
        TestDatabase::sqlite("audit-schema"),
    )
    .await;
}

#[cfg(feature = "database-container-tests")]
mod containers {
    use aster_forge_test::database::TestDatabase;
    use aster_forge_test::suite::TestContainerSuite;

    fn suite() -> TestContainerSuite {
        TestContainerSuite::new("aster-forge-audit-schema")
    }

    #[tokio::test]
    async fn postgres_schema_equals_entity() {
        let suite = suite();
        super::schema_equals_entity(
            TestDatabase::postgres(&suite, "audit_migrated").await,
            TestDatabase::postgres(&suite, "audit_expected").await,
        )
        .await;
    }

    #[tokio::test]
    async fn mysql_schema_equals_entity() {
        let suite = suite();
        super::schema_equals_entity(
            TestDatabase::mysql(&suite, "audit_migrated").await,
            TestDatabase::mysql(&suite, "audit_expected").await,
        )
        .await;
    }
}
