//! The migration set agrees with the entity: names, identifiers, and the migrated schema on every
//! backend (schema equals entity); the frozen legacy builders render the shipped SQL. These need
//! the crate-private entity, so they live here; the store and the startup contract are tested
//! through the public API in `tests/mail_outbox_table.rs`.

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

use super::{legacy, m20261204_000001_mail_outbox, migrations, names};
use crate::MailOutboxStore;
use crate::outbox::store::entity;

/// The `claimed_by` column holds exactly a runtime id.
#[test]
fn claimed_by_fits_a_runtime_id() {
    assert_eq!(aster_forge_utils::id::RuntimeId::BYTES, 40);
}

/// Every column, in table order.
const COLUMNS: &[&str] = &[
    names::ID,
    names::IDEMPOTENCY_KEY,
    names::REQUEST_DIGEST,
    names::TEMPLATE_CODE,
    names::TO_ADDRESS,
    names::TO_NAME,
    names::PAYLOAD_JSON,
    names::STATUS,
    names::ATTEMPT_COUNT,
    names::NEXT_ATTEMPT_AT,
    names::PROCESSING_STARTED_AT,
    names::CLAIM_STALE_AT,
    names::SENT_AT,
    names::LAST_ERROR,
    names::CREATED_AT,
    names::UPDATED_AT,
    names::STATE_VERSION,
    names::CLAIMED_BY,
    names::SUPERSEDE_KEY,
];

/// The entity carries its names as literals; the frozen entries use [`names`]. They agree.
#[test]
fn the_entity_uses_the_migration_names() {
    let spec = TableSpec::of::<entity::Entity>();
    assert_eq!(spec.table(), names::TABLE);
    assert_eq!(spec.columns(), COLUMNS, "entity columns, in table order");
}

/// The set is the mail domain's, declares exactly the store's tables, and its entry names are a
/// persistent contract: changing one breaks every database that recorded it.
#[test]
fn the_set_is_the_mail_domain_with_its_entries() {
    let set = migrations();
    assert_eq!(set.domain(), &crate::DOMAIN);
    assert_eq!(set.domain().to_string(), "com.astercosm.forge.mail");
    assert!(
        set.domain()
            .is_within(&aster_forge_utils::reverse_dns::ReverseDns::new(
                "com.astercosm.forge"
            ))
    );
    assert_eq!(
        <MailOutboxStore as ForgeStore>::DOMAIN,
        crate::DOMAIN,
        "the store and the set share one domain constant"
    );
    assert_eq!(
        m20261204_000001_mail_outbox::ENTRY.name(),
        "m20261204_000001_mail_outbox"
    );
    assert_eq!(m20261204_000001_mail_outbox::ENTRY.table(), names::TABLE);
}

#[test]
fn every_identifier_fits_the_postgres_limit() {
    assert_forge_identifiers(&m20261204_000001_mail_outbox::ENTRY);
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
            legacy::create_mail_outbox_table(DatabaseBackend::Postgres)
                .to_string(PostgresQueryBuilder),
        ),
        (
            "mysql",
            legacy::create_mail_outbox_table(DatabaseBackend::MySql).to_string(MysqlQueryBuilder),
        ),
        (
            "sqlite",
            legacy::create_mail_outbox_table(DatabaseBackend::Sqlite).to_string(SqliteQueryBuilder),
        ),
    ] {
        writeln!(rendered, "-- create_mail_outbox_table {label}\n{sql}")
            .expect("write to a String");
    }
    render_all(
        &mut rendered,
        "drop_mail_outbox_table",
        &legacy::drop_mail_outbox_table(),
    );
    render_all(
        &mut rendered,
        "create_mail_outbox_due_index",
        &legacy::create_mail_outbox_due_index(),
    );
    render_all(
        &mut rendered,
        "create_mail_outbox_processing_index",
        &legacy::create_mail_outbox_processing_index(),
    );
    render_all(
        &mut rendered,
        "create_mail_outbox_sent_at_index",
        &legacy::create_mail_outbox_sent_at_index(),
    );
    assert_eq!(rendered, include_str!("legacy_schema.sql"));
    assert_eq!(legacy::MAIL_OUTBOX_TABLE, "mail_outbox");
    assert_eq!(legacy::import().target(), names::TABLE);
    assert_eq!(legacy::import().source(), legacy::MAIL_OUTBOX_TABLE);
}

/// The table as the entity describes it, plus the indexes the entry creates and the byte-wise
/// idempotency key.
fn mail_outbox_table() -> EntityTable {
    use names::{
        CLAIM_STALE_AT, CREATED_AT, DUE_INDEX, IDEMPOTENCY_KEY, IDEMPOTENCY_KEY_INDEX,
        NEXT_ATTEMPT_AT, PROCESSING_INDEX, SENT_AT, SENT_AT_INDEX, STATUS, SUPERSEDE_INDEX,
        SUPERSEDE_KEY,
    };
    EntityTable::of::<entity::Entity>()
        .unique_index(IDEMPOTENCY_KEY_INDEX, &[IDEMPOTENCY_KEY])
        .binary_key(IDEMPOTENCY_KEY)
        .binary_key(names::CLAIMED_BY)
        .binary_key(STATUS)
        .binary_key(names::TEMPLATE_CODE)
        .index(DUE_INDEX, &[STATUS, NEXT_ATTEMPT_AT, CREATED_AT])
        .index(PROCESSING_INDEX, &[STATUS, CLAIM_STALE_AT, CREATED_AT])
        .index(SENT_AT_INDEX, &[SENT_AT])
        .index(SUPERSEDE_INDEX, &[SUPERSEDE_KEY, STATUS])
        .large_text(names::PAYLOAD_JSON)
}

/// A product without migrations of its own.
struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// Migrates `migrated` with the mail set only and compares it with the entity built on
/// `expected`.
async fn schema_equals_entity(migrated: TestDatabase, expected: TestDatabase) {
    let (migrated_db, expected_db) = (migrated.connect().await, expected.connect().await);
    run_product_migrations::<NoProduct>(
        &migrated_db,
        ForgeMigrations::new().extend(migrations()),
        &MigrationLockOptions::new("aster-forge-mail-schema-test"),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("mail migrations");
    assert_schema_equals_entities(
        &migrated_db,
        &expected_db,
        ForgeMigrations::new(),
        [mail_outbox_table()],
    )
    .await;
    assert_columns_compare_bytes(
        &migrated_db,
        names::TABLE,
        &[names::STATUS, names::TEMPLATE_CODE],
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
        TestDatabase::sqlite("mail-schema"),
        TestDatabase::sqlite("mail-schema"),
    )
    .await;
}

#[cfg(feature = "database-container-tests")]
mod containers {
    use aster_forge_test::database::TestDatabase;
    use aster_forge_test::suite::TestContainerSuite;

    fn suite() -> TestContainerSuite {
        TestContainerSuite::new("aster-forge-mail-schema")
    }

    #[tokio::test]
    async fn postgres_schema_equals_entity() {
        let suite = suite();
        super::schema_equals_entity(
            TestDatabase::postgres(&suite, "mail_migrated").await,
            TestDatabase::postgres(&suite, "mail_expected").await,
        )
        .await;
    }

    #[tokio::test]
    async fn mysql_schema_equals_entity() {
        let suite = suite();
        super::schema_equals_entity(
            TestDatabase::mysql(&suite, "mail_migrated").await,
            TestDatabase::mysql(&suite, "mail_expected").await,
        )
        .await;
    }
}
