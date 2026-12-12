//! Test support for the crates that own Forge tables (feature `test-support`, dev-dependencies
//! only): the checks every domain runs on its own migration entries.
//!
//! - [`assert_forge_identifiers`]: every identifier an entry's ([`ForgeEntry`]) builders produce at
//!   run time (columns, and the names `PostgreSQL` derives from them) fits `PostgreSQL`'s 63-byte
//!   limit; table and index names are checked at compile time (`ForgeTableName`, `ForgeIndex`).
//! - [`assert_expand_only`]: an `AddForgeColumns` entry renders only expand steps.
//! - [`assert_schema_equals_entities`]: a migrated database has exactly the schema its entities
//!   describe, plus the declared indexes, byte-wise keys, large text columns and foreign keys (the
//!   entities cannot express them),
//!   its Forge domains' tables exactly as Forge's migrations create them, and no undeclared Forge
//!   table. Forge domains check their own tables against their entities; products check theirs
//!   and pass the Forge sets they migrate with. Run it on `SQLite`, `PostgreSQL` and `MySQL`.
//! - [`capture_schema`]: one table's schema as its own database reports it ([`SchemaCapture`]),
//!   which the comparison is built on.
//! - [`assert_schema_snapshot`]: each table of a domain's set matches the snapshot committed in
//!   the domain crate (`schema/<backend>/<table>.sql`), and released entries never change.
//! - [`assert_byte_exact_keys`]: on `MySQL`, every string column of a product's unique indexes
//!   and primary keys is byte-exact, except an explicit allowlist.
//!
//! The functions panic on a mismatch, like assertions.
//!
//! For products' own upgrade tests: [`run_product_migrations_until`] runs the production migration
//! path, stopping the product's migrations before or through a named one
//! ([`ProductMigrationStop`]), so a test writes rows in the old shape and then finishes with
//! `run_product_migrations`.
//!
//! The comparison never models a catalog by hand: both sides are created on the same server, the
//! expected one from the entity, and each is captured from the server's own description of the
//! table (`PostgreSQL`'s deparsers, `MySQL`'s `SHOW CREATE TABLE`, `SQLite`'s stored `CREATE`
//! text), normalized only for noise. Whatever the server stores (precision, collation, partial
//! and expression indexes, generated columns, defaults) compares as the server stores it.
//!
//! **Every schema-check bug lands first as a failing case** in
//! `tests/fixtures/schema_cases/` (or, for the entity declarations, in `tests/schema_cases.rs`),
//! and its fix turns that case green. The cases are the check's regression suite: each
//! deliberately wrong DDL must capture differently, each equal shape the same.
#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]
#![cfg_attr(
    not(test),
    expect(
        clippy::panic,
        reason = "test support: a mismatch or a failed catalog query is a test failure"
    )
)]

mod byte_exact;
mod capture;
mod expand;
mod expected;
mod identifiers;
mod migrate_until;
mod snapshot;
mod sqlite_sql;

use std::collections::BTreeSet;

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, QueryResult, Statement,
};

pub use crate::forge::product_steps::ProductMigrationStop;
pub use byte_exact::{assert_byte_exact_keys, assert_columns_compare_bytes};
pub use capture::{SchemaCapture, capture_schema};
pub use expand::assert_expand_only;
pub use expected::EntityTable;
pub use identifiers::{ForgeEntry, assert_forge_identifiers};
pub use migrate_until::{MigrateUntilError, run_product_migrations_until};
pub use snapshot::{UPDATE_VARIABLE as UPDATE_SCHEMA_SNAPSHOTS, assert_schema_snapshot};

/// Asserts that `migrated` has exactly the schema its declarations describe, and holds no Forge
/// table (`aster_forge_*`, besides the migration history) nobody declared.
///
/// Two kinds of declaration, each table declared once:
///
/// - `tables`: each [`EntityTable`] must have the shape its entity and declarations describe. For
///   each one the expected side is created on `expected`, an empty database of the same backend:
///   the entity's create statement ([`EntityTable`] explains its declarations) and the declared
///   indexes.
/// - `forge`: the Forge domain sets whose tables must have the shape Forge's own migrations give
///   them, so a product checks the Forge tables it cannot name an entity for (Forge entities stay
///   private). The sets run on `expected`, through [`crate::run_product_migrations`], before the
///   entity tables are created there. A product passes the same sets it gives
///   [`crate::run_product_migrations`]; a Forge domain checking its own tables against its
///   entities passes the sets its own set requires, if any (#403).
///
/// ```ignore
/// assert_schema_equals_entities(
///     &migrated,
///     &expected,
///     product_migration::forge_migrations(),
///     [EntityTable::of::<user::Entity>().unique_index("idx_users_name", &["name"])],
/// )
/// .await;
/// ```
///
/// Each table is captured on both sides with [`capture_schema`] and must be equal; a mismatch
/// panics with the lines each side lacks (`-` expected, `+` migrated).
///
/// `migrated` must already be migrated, through [`crate::run_product_migrations`] with the same
/// sets. On `SQLite`, open `expected` with a one-connection pool, as `run_product_migrations`
/// expects of every `SQLite` database.
///
/// # Panics
///
/// On any difference, a table missing from `migrated`, an undeclared Forge table, a table declared
/// by both an [`EntityTable`] and a set of `forge`, sets that do not migrate, a declaration that
/// does not fit its entity, or a failed catalog query.
pub async fn assert_schema_equals_entities(
    migrated: &DatabaseConnection,
    expected: &DatabaseConnection,
    forge: crate::ForgeMigrations,
    tables: impl IntoIterator<Item = EntityTable>,
) {
    let backend = expected.get_database_backend();
    assert_eq!(
        migrated.get_database_backend(),
        backend,
        "both databases use one backend"
    );
    let forge_declared: BTreeSet<&'static str> = forge
        .tables()
        .unwrap_or_else(|error| panic!("the Forge sets are assembled wrong: {error}"))
        .into_iter()
        .collect();
    let tables: Vec<EntityTable> = tables.into_iter().collect();
    for table in &tables {
        assert!(
            !forge_declared.contains(table.table),
            "{} is declared twice: by an EntityTable and by a Forge set; declare each table once",
            table.table
        );
    }
    if !forge_declared.is_empty() {
        // The proof is dropped unused: no store is built from it, so nothing reads its clock.
        crate::run_product_migrations::<NoProductMigrations>(
            expected,
            forge,
            &crate::MigrationLockOptions::new("aster_forge_db_migration:schema_check"),
            aster_forge_db::clock::Clock::new(std::sync::Arc::new(
                aster_forge_utils::time::SystemClock,
            )),
        )
        .await
        .unwrap_or_else(|error| panic!("the Forge sets do not migrate the expected side: {error}"));
    }
    for name in &forge_declared {
        assert_same_table(migrated, expected, name, "Forge's migrations").await;
    }
    let mut declared: BTreeSet<String> = forge_declared
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    for table in tables {
        let name = table.table;
        declared.insert(name.to_owned());
        expected
            .execute(&table.create_statement(backend))
            .await
            .unwrap_or_else(|error| panic!("entity table {name}: {error}"));
        for index in &table.indexes {
            let mut create = Index::create();
            create.name(index.name).table(Alias::new(name));
            for column in &index.columns {
                create.col(Alias::new(*column));
            }
            if index.uniqueness == expected::Uniqueness::Unique {
                create.unique();
            }
            expected
                .execute(&create)
                .await
                .unwrap_or_else(|error| panic!("declared index {}: {error}", index.name));
        }
        assert_same_table(migrated, expected, name, "its entity").await;
    }
    let undeclared: Vec<String> = forge_tables(migrated)
        .await
        .into_iter()
        .filter(|table| !declared.contains(table))
        .collect();
    assert!(
        undeclared.is_empty(),
        "{undeclared:?} were migrated but not declared: add an EntityTable for each, or pass the \
         Forge set that declares it ({backend:?})"
    );
}

/// `name` on `migrated` captures the same as on `expected`, which `source` built.
async fn assert_same_table(
    migrated: &DatabaseConnection,
    expected: &DatabaseConnection,
    name: &str,
    source: &str,
) {
    let wanted = capture_schema(expected, name).await;
    let actual = capture_schema(migrated, name).await;
    assert!(
        actual == wanted,
        "{name} differs from {source} ({:?}); - expected, + migrated:\n{}",
        expected.get_database_backend(),
        wanted.diff(&actual)
    );
}

/// The expected side runs only the Forge sets.
struct NoProductMigrations;

impl MigratorTrait for NoProductMigrations {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// The Forge tables of `db` (`aster_forge_*`), without the migration history.
pub(super) async fn forge_tables(db: &DatabaseConnection) -> Vec<String> {
    let sql = match db.get_database_backend() {
        DatabaseBackend::Postgres => {
            "SELECT tablename::text FROM pg_tables WHERE schemaname = current_schema()"
        }
        DatabaseBackend::MySql => {
            "SELECT CAST(TABLE_NAME AS CHAR) FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE = 'BASE TABLE'"
        }
        _ => "SELECT name FROM sqlite_master WHERE type = 'table'",
    };
    let rows: Vec<QueryResult> = db
        .query_all_raw(Statement::from_string(db.get_database_backend(), sql))
        .await
        .unwrap_or_else(|error| panic!("catalog query ({sql}): {error}"));
    rows.iter()
        .map(|row| {
            row.try_get_by_index::<String>(0)
                .unwrap_or_else(|error| panic!("table name: {error}"))
        })
        .filter(|table| table.starts_with("aster_forge_") && table != crate::FORGE_MIGRATION_TABLE)
        .collect()
}
