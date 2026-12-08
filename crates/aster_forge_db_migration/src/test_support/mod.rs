//! Test support for the crates that own Forge tables (feature `test-support`, dev-dependencies
//! only): the checks every domain runs on its own migration entries.
//!
//! - [`assert_forge_identifiers`]: every identifier an entry's ([`ForgeEntry`]) builders produce at
//!   run time (columns, and the names `PostgreSQL` derives from them) fits `PostgreSQL`'s 63-byte
//!   limit; table and index names are checked at compile time (`ForgeTableName`, `ForgeIndex`).
//! - [`assert_expand_only`]: an `AddForgeColumns` entry renders only expand steps.
//! - [`assert_schema_equals_entities`]: a database migrated by the domain's entries has exactly
//!   the schema its entities describe, plus the declared indexes and byte-wise keys (the entities
//!   cannot express them), and no undeclared Forge table. Run it on `SQLite`, `PostgreSQL` and
//!   `MySQL`.
//! - [`capture_schema`]: one table's schema as its own database reports it ([`SchemaCapture`]),
//!   which the comparison is built on.
//! - [`assert_schema_snapshot`]: each table of a domain's set matches the snapshot committed in
//!   the domain crate (`schema/<backend>/<table>.sql`), and released entries never change.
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
#![cfg_attr(
    not(test),
    expect(
        clippy::panic,
        reason = "test support: a mismatch or a failed catalog query is a test failure"
    )
)]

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
pub use capture::{SchemaCapture, capture_schema};
pub use expand::assert_expand_only;
pub use expected::EntityTable;
pub use identifiers::{ForgeEntry, assert_forge_identifiers};
pub use migrate_until::{MigrateUntilError, run_product_migrations_until};
pub use snapshot::{UPDATE_VARIABLE as UPDATE_SCHEMA_SNAPSHOTS, assert_schema_snapshot};

/// Asserts that every table of `tables`, as the migrations created it on `migrated`, has exactly
/// the shape its entity and declarations describe, and that `migrated` holds no other Forge table
/// (`aster_forge_*`, besides the migration history).
///
/// For each table the expected side is created on `expected`, an empty database of the same
/// backend: the entity's create statement ([`EntityTable`] explains its declarations) and the
/// declared indexes. Both tables are captured with [`capture_schema`] and must be equal; a
/// mismatch panics with the lines each side lacks (`-` expected, `+` migrated).
///
/// `migrated` must already be migrated, through `run_product_migrations` with the domain's set.
///
/// # Panics
///
/// On any difference, a table missing from `migrated`, an undeclared Forge table, a declaration
/// that does not fit its entity, or a failed catalog query.
pub async fn assert_schema_equals_entities(
    migrated: &DatabaseConnection,
    expected: &DatabaseConnection,
    tables: impl IntoIterator<Item = EntityTable>,
) {
    let backend = expected.get_database_backend();
    assert_eq!(
        migrated.get_database_backend(),
        backend,
        "both databases use one backend"
    );
    let mut declared = BTreeSet::new();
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
            if index.unique {
                create.unique();
            }
            expected
                .execute(&create)
                .await
                .unwrap_or_else(|error| panic!("declared index {}: {error}", index.name));
        }
        let wanted = capture_schema(expected, name).await;
        let actual = capture_schema(migrated, name).await;
        assert!(
            actual == wanted,
            "{name} differs from its entity ({backend:?}); - expected, + migrated:\n{}",
            wanted.diff(&actual)
        );
    }
    let undeclared: Vec<String> = forge_tables(migrated)
        .await
        .into_iter()
        .filter(|table| !declared.contains(table))
        .collect();
    assert!(
        undeclared.is_empty(),
        "{undeclared:?} were migrated but not declared: add an EntityTable for each ({backend:?})"
    );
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
