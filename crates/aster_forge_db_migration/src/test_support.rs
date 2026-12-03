//! Test support for the crates that own Forge tables (feature `test-support`, dev-dependencies
//! only): the checks every domain runs on its own migration entries.
//!
//! - [`assert_forge_identifiers`]: every identifier an entry creates carries the Forge prefix and
//!   fits `PostgreSQL`'s 63-byte limit.
//! - [`assert_schema_equals_entities`]: a database migrated by the domain's entries has exactly
//!   the schema its entities describe, plus the declared indexes (the entities cannot express
//!   them). Run it on `SQLite`, `PostgreSQL` and `MySQL`.
//!
//! The functions panic on a mismatch, like assertions.
#![cfg_attr(
    not(test),
    expect(
        clippy::panic,
        reason = "test support: a mismatch or a failed catalog query is a test failure"
    )
)]

use std::collections::{BTreeMap, BTreeSet};

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::sea_query::{
    MysqlQueryBuilder, PostgresQueryBuilder, SqliteQueryBuilder,
};
use sea_orm_migration::sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, EntityTrait, QueryResult, Schema,
    Statement,
};

use crate::CreateForgeTable;

/// `PostgreSQL`'s identifier limit in bytes (`MySQL`'s is 64).
const IDENTIFIER_LIMIT: usize = 63;

/// Asserts that every identifier `entry` creates fits `PostgreSQL`'s 63-byte limit (and so
/// `MySQL`'s 64): the table, column and index names on every backend, and the names `PostgreSQL`
/// derives itself (`<table>_pkey`, and `<table>_id_seq` for an auto-increment key), plus the
/// history table's. The table starts with `aster_forge_` and every index with
/// `idx_aster_forge_`. Names are chosen to fit; nothing may rely on truncation.
///
/// # Panics
///
/// When an identifier is too long or lacks the Forge prefix.
pub fn assert_forge_identifiers(entry: &CreateForgeTable) {
    let table = entry.table();
    assert!(
        table.starts_with("aster_forge_"),
        "{table} has the Forge prefix"
    );
    let mut names = vec![
        crate::FORGE_MIGRATION_TABLE.to_owned(),
        format!("{}_pkey", crate::FORGE_MIGRATION_TABLE),
        format!("{table}_pkey"),
        format!("{table}_id_seq"),
    ];
    for backend in [
        DatabaseBackend::Postgres,
        DatabaseBackend::MySql,
        DatabaseBackend::Sqlite,
    ] {
        let create = entry.create_statement(backend);
        names.extend(quoted_identifiers(&create.to_string(PostgresQueryBuilder)));
        names.extend(quoted_identifiers(&create.to_string(MysqlQueryBuilder)));
        names.extend(quoted_identifiers(&create.to_string(SqliteQueryBuilder)));
    }
    for (name, index) in entry.index_statements() {
        assert!(
            name.starts_with("idx_aster_forge_"),
            "{name} has the Forge prefix"
        );
        names.push(name.to_owned());
        names.extend(quoted_identifiers(&index.to_string(PostgresQueryBuilder)));
        names.extend(quoted_identifiers(&index.to_string(MysqlQueryBuilder)));
    }
    for name in names {
        assert!(
            name.len() <= IDENTIFIER_LIMIT,
            "{name} is {} bytes",
            name.len()
        );
    }
}

/// Quoted identifiers of a rendered statement.
fn quoted_identifiers(sql: &str) -> Vec<String> {
    let mut found = Vec::new();
    for quote in ['"', '`'] {
        let mut parts = sql.split(quote);
        parts.next();
        while let (Some(identifier), Some(_)) = (parts.next(), parts.next()) {
            found.push(identifier.to_owned());
        }
    }
    found
}

/// One table as its entity describes it, plus the named indexes its migration entries create
/// (the entity cannot express them). Unique keys the entity declares (`#[sea_orm(unique)]`) are
/// compared as unique column sets, whatever their index name.
///
/// ```ignore
/// EntityTable::of::<entity::Entity>()
///     .index(names::CREATED_AT_INDEX, &[names::CREATED_AT])
///     .unique_index(names::KEY_INDEX, &[names::KEY])
/// ```
#[must_use = "pass it to assert_schema_equals_entities"]
pub struct EntityTable {
    table: &'static str,
    create: fn(DatabaseBackend) -> TableCreateStatement,
    indexes: Vec<DeclaredIndex>,
}

/// A named index a migration creates.
struct DeclaredIndex {
    name: &'static str,
    unique: bool,
    columns: Vec<&'static str>,
}

impl EntityTable {
    /// The table of entity `E`, without declared indexes yet.
    pub fn of<E: EntityTrait>() -> Self {
        Self {
            table: E::default().table_name(),
            create: create_from_entity::<E>,
            indexes: Vec::new(),
        }
    }

    /// Declares a non-unique index `name` on `columns`, in order.
    pub fn index(self, name: &'static str, columns: &[&'static str]) -> Self {
        self.declare(name, false, columns)
    }

    /// Declares a unique index `name` on `columns`, in order.
    pub fn unique_index(self, name: &'static str, columns: &[&'static str]) -> Self {
        self.declare(name, true, columns)
    }

    fn declare(mut self, name: &'static str, unique: bool, columns: &[&'static str]) -> Self {
        self.indexes.push(DeclaredIndex {
            name,
            unique,
            columns: columns.to_vec(),
        });
        self
    }
}

fn create_from_entity<E: EntityTrait>(backend: DatabaseBackend) -> TableCreateStatement {
    Schema::new(backend).create_table_from_entity(E::default())
}

/// Asserts that every table of `tables`, as the migrations created it on `migrated`, has exactly
/// the shape its entity and declared indexes describe: columns (type, nullability, default,
/// auto-increment), primary key, unique column sets and named indexes. The entity side is built on
/// `expected`, an empty database of the same backend (`Schema::create_table_from_entity` plus the
/// declared indexes) and introspected the same way, so both sides go through one catalog reader.
///
/// `migrated` must already be migrated, through `run_product_migrations` with the domain's set.
/// One difference is normalized, on `MySQL` only: the migrations' `datetime(6)` (microseconds,
/// the full date range) against the entity's `DateTimeUtc`, which maps to `timestamp`. A
/// round trip through the store checks the precision.
///
/// # Panics
///
/// On any difference, a table missing from `migrated`, or a failed catalog query.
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
    for table in tables {
        expected
            .execute(&(table.create)(backend))
            .await
            .unwrap_or_else(|error| panic!("entity table {}: {error}", table.table));
        for declared in &table.indexes {
            let mut index = Index::create();
            index.name(declared.name).table(Alias::new(table.table));
            for column in &declared.columns {
                index.col(Alias::new(*column));
            }
            if declared.unique {
                index.unique();
            }
            expected
                .execute(&index)
                .await
                .unwrap_or_else(|error| panic!("declared index {}: {error}", declared.name));
        }
        let name = table.table;
        let actual = introspect(migrated, name).await;
        let mut wanted = introspect(expected, name).await;
        assert!(!actual.columns.is_empty(), "{name} was migrated");
        // The entity declares a unique key as a column constraint; a migration as a named unique
        // index. The unique column sets are compared either way; the names come from the
        // declared set.
        wanted.named_indexes = table
            .indexes
            .into_iter()
            .map(|declared| {
                (
                    declared.name.to_owned(),
                    (
                        declared.unique,
                        declared.columns.into_iter().map(str::to_owned).collect(),
                    ),
                )
            })
            .collect();
        assert_eq!(
            actual.columns, wanted.columns,
            "{name} columns ({backend:?})"
        );
        assert_eq!(
            actual.primary_key, wanted.primary_key,
            "{name} primary key ({backend:?})"
        );
        assert_eq!(
            actual.unique, wanted.unique,
            "{name} unique keys ({backend:?})"
        );
        assert_eq!(
            actual.named_indexes, wanted.named_indexes,
            "{name} indexes ({backend:?})"
        );
    }
}

/// One column as the catalog describes it, normalized across backends.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Column {
    kind: String,
    nullable: bool,
    default: Option<String>,
    auto_increment: bool,
}

/// One table as the catalog describes it.
#[derive(Debug, Default, PartialEq, Eq)]
struct Shape {
    columns: BTreeMap<String, Column>,
    primary_key: Vec<String>,
    /// Unique column sets other than the primary key, whatever their index or constraint name.
    unique: BTreeSet<Vec<String>>,
    /// Indexes by name (primary key and unnamed constraint indexes excluded): unique, columns.
    named_indexes: BTreeMap<String, (bool, Vec<String>)>,
}

async fn rows(db: &DatabaseConnection, sql: &str, table: &str) -> Vec<QueryResult> {
    db.query_all_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        sql,
        [table.into()],
    ))
    .await
    .unwrap_or_else(|error| panic!("catalog query ({sql}): {error}"))
}

fn text(row: &QueryResult, index: usize) -> Option<String> {
    row.try_get_by_index::<Option<String>>(index)
        .unwrap_or_else(|error| panic!("catalog column {index}: {error}"))
}

/// Normalizes a type name: lower case, `MySQL`'s `tinyint(1)` is a boolean, `int` and `int4` are
/// `integer`. One timestamp pair is allowlisted, on `MySQL` only: the migrations' `datetime(6)`
/// and the entity's `DateTimeUtc`, which maps to plain `timestamp`. Any other spelling or
/// precision (`datetime(0)`, `timestamp(6)`, which ends in 2038) is kept, and so is
/// `PostgreSQL`'s `timestamp with time zone` against `timestamp without time zone`.
fn kind(backend: DatabaseBackend, raw: &str) -> String {
    let raw = raw.trim().to_ascii_lowercase();
    match raw.as_str() {
        "tinyint(1)" | "bool" | "boolean" => "boolean".to_owned(),
        "int" | "int4" | "integer" => "integer".to_owned(),
        "int8" | "bigint" => "bigint".to_owned(),
        "datetime(6)" | "timestamp" if backend == DatabaseBackend::MySql => "timestamp".to_owned(),
        value => value
            .replace("character varying", "varchar")
            .replace(' ', ""),
    }
}

/// Normalizes a default: no casts, no quotes, booleans as `true`/`false`.
fn default(raw: Option<String>, kind: &str) -> Option<String> {
    let raw = raw?;
    if raw.eq_ignore_ascii_case("null") || raw.starts_with("nextval(") {
        return None;
    }
    let value = raw
        .split("::")
        .next()
        .unwrap_or(&raw)
        .trim()
        .trim_matches('\'')
        .to_owned();
    Some(if kind == "boolean" {
        match value.to_ascii_lowercase().as_str() {
            "0" | "false" | "f" => "false".to_owned(),
            "1" | "true" | "t" => "true".to_owned(),
            other => other.to_owned(),
        }
    } else {
        value
    })
}

async fn introspect(db: &DatabaseConnection, table: &str) -> Shape {
    match db.get_database_backend() {
        DatabaseBackend::Postgres => introspect_postgres(db, table).await,
        DatabaseBackend::MySql => introspect_mysql(db, table).await,
        _ => introspect_sqlite(db, table).await,
    }
}

async fn introspect_postgres(db: &DatabaseConnection, table: &str) -> Shape {
    let mut shape = Shape::default();
    for row in rows(
        db,
        "SELECT column_name::text, data_type::text, \
         CAST(character_maximum_length AS TEXT), is_nullable::text, column_default::text, \
         is_identity::text FROM information_schema.columns \
         WHERE table_schema = current_schema() AND table_name = $1",
        table,
    )
    .await
    {
        let name = text(&row, 0).unwrap_or_default();
        let mut raw = text(&row, 1).unwrap_or_default();
        // The catalog's type name keeps `character` (padded) apart from `character varying`.
        if let Some(length) = text(&row, 2) {
            raw = match raw.as_str() {
                "character varying" => format!("varchar({length})"),
                "character" => format!("char({length})"),
                other => format!("{other}({length})"),
            };
        }
        let kind = kind(DatabaseBackend::Postgres, &raw);
        let raw_default = text(&row, 4);
        let auto_increment = text(&row, 5).as_deref() == Some("YES")
            || raw_default
                .as_deref()
                .is_some_and(|value| value.starts_with("nextval("));
        shape.columns.insert(
            name,
            Column {
                default: default(raw_default, &kind),
                nullable: text(&row, 3).as_deref() == Some("YES"),
                kind,
                auto_increment,
            },
        );
    }
    for row in rows(
        db,
        "SELECT i.relname::text, CAST(ix.indisunique AS TEXT), CAST(ix.indisprimary AS TEXT), \
         CAST(c.contype AS TEXT), array_to_string(array_agg(a.attname::text ORDER BY k.n), ',') \
         FROM pg_index ix JOIN pg_class i ON i.oid = ix.indexrelid \
         JOIN LATERAL unnest(ix.indkey) WITH ORDINALITY AS k(attnum, n) ON true \
         JOIN pg_attribute a ON a.attrelid = ix.indrelid AND a.attnum = k.attnum \
         LEFT JOIN pg_constraint c ON c.conindid = ix.indexrelid \
         WHERE ix.indrelid = to_regclass($1) \
         GROUP BY i.relname, ix.indisunique, ix.indisprimary, c.contype",
        table,
    )
    .await
    {
        let name = text(&row, 0).unwrap_or_default();
        let unique = text(&row, 1).as_deref() == Some("true");
        let primary = text(&row, 2).as_deref() == Some("true");
        let constraint = text(&row, 3).is_some();
        let columns: Vec<String> = text(&row, 4)
            .unwrap_or_default()
            .split(',')
            .map(str::to_owned)
            .collect();
        record_index(&mut shape, &name, unique, primary, constraint, columns);
    }
    shape
}

async fn introspect_mysql(db: &DatabaseConnection, table: &str) -> Shape {
    let mut shape = Shape::default();
    for row in rows(
        db,
        "SELECT column_name, CAST(column_type AS CHAR), is_nullable, column_default, extra \
         FROM information_schema.columns WHERE table_schema = DATABASE() AND table_name = ?",
        table,
    )
    .await
    {
        let kind = kind(DatabaseBackend::MySql, &text(&row, 1).unwrap_or_default());
        shape.columns.insert(
            text(&row, 0).unwrap_or_default(),
            Column {
                default: default(text(&row, 3), &kind),
                nullable: text(&row, 2).as_deref() == Some("YES"),
                auto_increment: text(&row, 4).is_some_and(|extra| extra.contains("auto_increment")),
                kind,
            },
        );
    }
    let mut indexes: BTreeMap<String, (bool, Vec<(i64, String)>)> = BTreeMap::new();
    for row in rows(
        db,
        "SELECT index_name, CAST(non_unique AS CHAR), column_name, CAST(seq_in_index AS CHAR) \
         FROM information_schema.statistics WHERE table_schema = DATABASE() AND table_name = ?",
        table,
    )
    .await
    {
        let entry = indexes
            .entry(text(&row, 0).unwrap_or_default())
            .or_insert((text(&row, 1).as_deref() == Some("0"), Vec::new()));
        entry.1.push((
            text(&row, 3).and_then(|seq| seq.parse().ok()).unwrap_or(0),
            text(&row, 2).unwrap_or_default(),
        ));
    }
    for (name, (unique, mut columns)) in indexes {
        columns.sort();
        let columns = columns.into_iter().map(|(_, column)| column).collect();
        let primary = name == "PRIMARY";
        // A unique column constraint gets an index named after the column.
        let constraint = unique && !primary && !name.starts_with("idx_");
        record_index(&mut shape, &name, unique, primary, constraint, columns);
    }
    shape
}

async fn introspect_sqlite(db: &DatabaseConnection, table: &str) -> Shape {
    let mut shape = Shape::default();
    let create_sql: String = rows(
        db,
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?",
        table,
    )
    .await
    .first()
    .and_then(|row| text(row, 0))
    .unwrap_or_default();
    let mut primary_key = Vec::new();
    for row in rows(
        db,
        "SELECT name, type, CAST(\"notnull\" AS TEXT), dflt_value, CAST(pk AS TEXT) \
         FROM pragma_table_info(?)",
        table,
    )
    .await
    {
        let name = text(&row, 0).unwrap_or_default();
        let kind = kind(DatabaseBackend::Sqlite, &text(&row, 1).unwrap_or_default());
        let primary = text(&row, 4).as_deref() != Some("0");
        if primary {
            primary_key.push(name.clone());
        }
        shape.columns.insert(
            name,
            Column {
                default: default(text(&row, 3), &kind),
                nullable: text(&row, 2).as_deref() == Some("0"),
                auto_increment: primary
                    && create_sql.to_ascii_uppercase().contains("AUTOINCREMENT"),
                kind,
            },
        );
    }
    shape.primary_key = primary_key;
    for row in rows(
        db,
        "SELECT name, CAST(\"unique\" AS TEXT), origin FROM pragma_index_list(?)",
        table,
    )
    .await
    {
        let name = text(&row, 0).unwrap_or_default();
        let origin = text(&row, 2).unwrap_or_default();
        let columns: Vec<String> = rows(
            db,
            "SELECT name FROM pragma_index_info(?) ORDER BY seqno",
            &name,
        )
        .await
        .iter()
        .map(|column| text(column, 0).unwrap_or_default())
        .collect();
        record_index(
            &mut shape,
            &name,
            text(&row, 1).as_deref() == Some("1"),
            origin == "pk",
            origin == "u",
            columns,
        );
    }
    shape
}

fn record_index(
    shape: &mut Shape,
    name: &str,
    unique: bool,
    primary: bool,
    constraint: bool,
    columns: Vec<String>,
) {
    if primary {
        if shape.primary_key.is_empty() {
            shape.primary_key = columns;
        }
        return;
    }
    if unique {
        shape.unique.insert(columns.clone());
    }
    if !constraint {
        shape
            .named_indexes
            .insert(name.to_owned(), (unique, columns));
    }
}
