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
use sea_orm_migration::sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, EntityTrait, QueryResult, Schema,
    Statement,
};

use crate::CreateForgeTable;

/// `PostgreSQL`'s identifier limit in bytes (`MySQL`'s is 64).
const IDENTIFIER_LIMIT: usize = 63;

/// Asserts that every identifier `entry` creates fits `PostgreSQL`'s 63-byte limit (and so
/// `MySQL`'s 64): the table, column and index names, read from the statement builders on every
/// backend (never from rendered SQL, where a quoted default could pass for a name), and the names
/// `PostgreSQL` derives itself: `<table>_pkey`, `<table>_<column>_seq` for each auto-increment
/// column and `<table>_<column>_key` for each column-level unique constraint, plus the history
/// table's. The table starts with `aster_forge_` and every index with `idx_aster_forge_`. Names are
/// chosen to fit; nothing may rely on truncation.
///
/// # Panics
///
/// When an identifier is too long or lacks the Forge prefix.
pub fn assert_forge_identifiers(entry: &CreateForgeTable) {
    for name in forge_identifiers(entry) {
        assert!(
            name.len() <= IDENTIFIER_LIMIT,
            "{name} is {} bytes",
            name.len()
        );
    }
}

/// Every identifier `entry` creates or makes `PostgreSQL` derive; panics on a missing prefix.
fn forge_identifiers(entry: &CreateForgeTable) -> Vec<String> {
    let table = entry.table();
    assert!(
        table.starts_with("aster_forge_"),
        "{table} has the Forge prefix"
    );
    let mut names = vec![
        table.to_owned(),
        crate::FORGE_MIGRATION_TABLE.to_owned(),
        format!("{}_pkey", crate::FORGE_MIGRATION_TABLE),
        format!("{table}_pkey"),
    ];
    for backend in [
        DatabaseBackend::Postgres,
        DatabaseBackend::MySql,
        DatabaseBackend::Sqlite,
    ] {
        let create = entry.create_statement(backend);
        // Indexes and foreign keys declared inside the create statement are named too.
        for index in create.get_indexes() {
            let spec = index.get_index_spec();
            names.extend(spec.get_name().map(str::to_owned));
            names.extend(spec.get_column_names());
        }
        for foreign_key in create.get_foreign_key_create_stmts() {
            names.extend(foreign_key.get_foreign_key().get_name().map(str::to_owned));
        }
        for column in create.get_columns() {
            let name = column.get_column_name();
            let spec = column.get_column_spec();
            if spec.auto_increment {
                names.push(format!("{table}_{name}_seq"));
            }
            if spec.unique {
                names.push(format!("{table}_{name}_key"));
            }
            names.push(name);
        }
    }
    for (name, index) in entry.index_statements() {
        assert!(
            name.starts_with("idx_aster_forge_"),
            "{name} has the Forge prefix"
        );
        names.push(name.to_owned());
        let spec = index.get_index_spec();
        names.extend(spec.get_name().map(str::to_owned));
        names.extend(spec.get_column_names());
    }
    names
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
/// One difference is normalized, on `MySQL` only and in one direction: an entity `DateTimeUtc`
/// maps to `timestamp` there, and the migration must create `datetime(6)` (microseconds, the full
/// date range) for it. A migrated plain `timestamp` fails.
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
        if backend == DatabaseBackend::MySql {
            for column in wanted.columns.values_mut() {
                if column.kind == "timestamp" {
                    "datetime(6)".clone_into(&mut column.kind);
                }
            }
        }
        // The entity declares a unique key as a column constraint; a migration as a named unique
        // index. The unique column sets are compared either way; the names come from the
        // declared set.
        wanted.named_indexes = table
            .indexes
            .into_iter()
            .map(|declared| {
                (
                    declared.name.to_owned(),
                    IndexShape {
                        unique: declared.unique,
                        partial: false,
                        columns: declared.columns.into_iter().map(str::to_owned).collect(),
                    },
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

/// One named index as the catalog describes it.
#[derive(Debug, PartialEq, Eq)]
struct IndexShape {
    unique: bool,
    /// Covers only the rows of a `WHERE` predicate. Declared indexes are always full.
    partial: bool,
    /// Columns in index order; a `MySQL` prefix index column is written `name(length)`.
    columns: Vec<String>,
}

/// One table as the catalog describes it.
#[derive(Debug, Default, PartialEq, Eq)]
struct Shape {
    columns: BTreeMap<String, Column>,
    primary_key: Vec<String>,
    /// Unique column sets other than the primary key, whatever their index or constraint name.
    unique: BTreeSet<Vec<String>>,
    /// Indexes by name (primary key and unnamed constraint indexes excluded).
    named_indexes: BTreeMap<String, IndexShape>,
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
/// `integer`. Timestamp spellings and precisions are kept as the catalog reports them; the one
/// allowed `MySQL` difference is applied to the entity side in [`assert_schema_equals_entities`].
fn kind(raw: &str) -> String {
    let raw = raw.trim().to_ascii_lowercase();
    match raw.as_str() {
        "tinyint(1)" | "bool" | "boolean" => "boolean".to_owned(),
        "int" | "int4" | "integer" => "integer".to_owned(),
        "int8" | "bigint" => "bigint".to_owned(),
        value => value
            .replace("character varying", "varchar")
            .replace(' ', ""),
    }
}

/// Normalizes a default: the content of a quoted literal (`''` unescaped) without the cast
/// `PostgreSQL` appends after it, an unquoted `PostgreSQL` expression without its trailing cast,
/// anything else as the catalog shows it; booleans as `true`/`false`. A `::` inside a literal
/// is content, never a cast.
fn default(backend: DatabaseBackend, raw: Option<String>, kind: &str) -> Option<String> {
    let raw = raw?;
    let raw = raw.trim();
    if raw.eq_ignore_ascii_case("null") || raw.starts_with("nextval(") {
        return None;
    }
    let value = if let Some(literal) = raw.strip_prefix('\'') {
        quoted_literal(literal)
    } else if backend == DatabaseBackend::Postgres {
        raw.split_once("::")
            .map_or(raw, |(value, _cast)| value)
            .trim()
            .to_owned()
    } else {
        raw.to_owned()
    };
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

/// The content of a single-quoted SQL literal whose opening quote is already consumed, up to the
/// closing quote; `''` is an escaped quote. Whatever follows (a cast) is ignored.
fn quoted_literal(rest: &str) -> String {
    let mut value = String::new();
    let mut chars = rest.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '\'' {
            if chars.peek() == Some(&'\'') {
                chars.next();
            } else {
                break;
            }
        }
        value.push(character);
    }
    value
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
         is_identity::text, CAST(datetime_precision AS TEXT) FROM information_schema.columns \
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
        // `timestamp(0)` and `timestamp(6)` share a data type: the precision tells them apart.
        if (raw.starts_with("timestamp") || raw.starts_with("time ") || raw == "time")
            && let Some(precision) = text(&row, 6)
        {
            raw = format!("{raw}({precision})");
        }
        let kind = kind(&raw);
        let raw_default = text(&row, 4);
        let auto_increment = text(&row, 5).as_deref() == Some("YES")
            || raw_default
                .as_deref()
                .is_some_and(|value| value.starts_with("nextval("));
        shape.columns.insert(
            name,
            Column {
                default: default(DatabaseBackend::Postgres, raw_default, &kind),
                nullable: text(&row, 3).as_deref() == Some("YES"),
                kind,
                auto_increment,
            },
        );
    }
    for row in rows(
        db,
        "SELECT i.relname::text, CAST(ix.indisunique AS TEXT), CAST(ix.indisprimary AS TEXT), \
         CAST(c.contype AS TEXT), \
         array_to_string(array_agg(COALESCE(a.attname::text, '<expression>') ORDER BY k.n), ','), \
         CAST(ix.indpred IS NOT NULL AS TEXT) \
         FROM pg_index ix JOIN pg_class i ON i.oid = ix.indexrelid \
         JOIN LATERAL unnest(ix.indkey) WITH ORDINALITY AS k(attnum, n) ON true \
         LEFT JOIN pg_attribute a ON a.attrelid = ix.indrelid AND a.attnum = k.attnum \
         LEFT JOIN pg_constraint c ON c.conindid = ix.indexrelid \
         WHERE ix.indrelid = to_regclass($1) \
         GROUP BY i.relname, ix.indisunique, ix.indisprimary, c.contype, ix.indpred IS NOT NULL",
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
        let partial = text(&row, 5).as_deref() == Some("true");
        record_index(
            &mut shape,
            &name,
            IndexKind {
                unique,
                primary,
                constraint,
                partial,
            },
            columns,
        );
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
        let kind = kind(&text(&row, 1).unwrap_or_default());
        shape.columns.insert(
            text(&row, 0).unwrap_or_default(),
            Column {
                default: default(DatabaseBackend::MySql, text(&row, 3), &kind),
                nullable: text(&row, 2).as_deref() == Some("YES"),
                auto_increment: text(&row, 4).is_some_and(|extra| extra.contains("auto_increment")),
                kind,
            },
        );
    }
    let mut indexes: BTreeMap<String, (bool, Vec<(i64, String)>)> = BTreeMap::new();
    for row in rows(
        db,
        "SELECT index_name, CAST(non_unique AS CHAR), column_name, CAST(seq_in_index AS CHAR), \
         CAST(sub_part AS CHAR) \
         FROM information_schema.statistics WHERE table_schema = DATABASE() AND table_name = ?",
        table,
    )
    .await
    {
        let entry = indexes
            .entry(text(&row, 0).unwrap_or_default())
            .or_insert((text(&row, 1).as_deref() == Some("0"), Vec::new()));
        let column = text(&row, 2).unwrap_or_default();
        // A prefix index (`key(8)`) is not an index on the whole column.
        let column = match text(&row, 4) {
            Some(prefix) => format!("{column}({prefix})"),
            None => column,
        };
        entry.1.push((
            text(&row, 3).and_then(|seq| seq.parse().ok()).unwrap_or(0),
            column,
        ));
    }
    for (name, (unique, mut columns)) in indexes {
        columns.sort();
        let columns = columns.into_iter().map(|(_, column)| column).collect();
        let primary = name == "PRIMARY";
        // A unique column constraint gets an index named after the column.
        let constraint = unique && !primary && !name.starts_with("idx_");
        record_index(
            &mut shape,
            &name,
            IndexKind {
                unique,
                primary,
                constraint,
                // MySQL has no partial indexes.
                partial: false,
            },
            columns,
        );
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
    let autoincrement = sql_words(&create_sql)
        .iter()
        .any(|word| word.eq_ignore_ascii_case("AUTOINCREMENT"));
    // (position in the key, column); `pk` is the 1-based position, 0 outside the key.
    let mut primary_key: Vec<(i64, String)> = Vec::new();
    for row in rows(
        db,
        // `table_xinfo` also lists generated columns (`hidden` 2 and 3); `hidden` 1 is a
        // virtual table's hidden column, which a table never has.
        "SELECT name, type, CAST(\"notnull\" AS TEXT), dflt_value, CAST(pk AS TEXT) \
         FROM pragma_table_xinfo(?) WHERE hidden <> 1",
        table,
    )
    .await
    {
        let name = text(&row, 0).unwrap_or_default();
        let kind = kind(&text(&row, 1).unwrap_or_default());
        let position: i64 = text(&row, 4).and_then(|pk| pk.parse().ok()).unwrap_or(0);
        let primary = position > 0;
        if primary {
            primary_key.push((position, name.clone()));
        }
        shape.columns.insert(
            name,
            Column {
                default: default(DatabaseBackend::Sqlite, text(&row, 3), &kind),
                nullable: text(&row, 2).as_deref() == Some("0"),
                auto_increment: primary && autoincrement,
                kind,
            },
        );
    }
    primary_key.sort();
    shape.primary_key = primary_key.into_iter().map(|(_, column)| column).collect();
    for row in rows(
        db,
        "SELECT name, CAST(\"unique\" AS TEXT), origin, CAST(partial AS TEXT) \
         FROM pragma_index_list(?)",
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
            IndexKind {
                unique: text(&row, 1).as_deref() == Some("1"),
                primary: origin == "pk",
                constraint: origin == "u",
                partial: text(&row, 3).as_deref() == Some("1"),
            },
            columns,
        );
    }
    shape
}

/// What kind of index a catalog row describes.
#[derive(Clone, Copy)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "four independent catalog flags, read as reported"
)]
struct IndexKind {
    unique: bool,
    primary: bool,
    /// Backs a constraint (named after it, not by the migration).
    constraint: bool,
    partial: bool,
}

/// The bare words of a SQL statement: string literals, quoted identifiers (`"…"`, `` `…` ``,
/// `[…]`) and comments are skipped, so a keyword is found only where SQL reads it as one.
fn sql_words(sql: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut chars = sql.chars().peekable();
    while let Some(character) = chars.next() {
        let closing = match character {
            '\'' => Some('\''),
            '"' => Some('"'),
            '`' => Some('`'),
            '[' => Some(']'),
            _ => None,
        };
        if let Some(closing) = closing {
            // A doubled closing quote is an escaped one and stays inside.
            while let Some(inner) = chars.next() {
                if inner == closing {
                    if closing != ']' && chars.peek() == Some(&closing) {
                        chars.next();
                        continue;
                    }
                    break;
                }
            }
        } else if character == '-' && chars.peek() == Some(&'-') {
            for inner in chars.by_ref() {
                if inner == '\n' {
                    break;
                }
            }
        } else if character == '/' && chars.peek() == Some(&'*') {
            chars.next();
            let mut previous = ' ';
            for inner in chars.by_ref() {
                if previous == '*' && inner == '/' {
                    break;
                }
                previous = inner;
            }
        } else if character.is_ascii_alphanumeric() || character == '_' {
            word.push(character);
            continue;
        }
        if !word.is_empty() {
            words.push(std::mem::take(&mut word));
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

fn record_index(shape: &mut Shape, name: &str, kind: IndexKind, columns: Vec<String>) {
    if kind.primary {
        if shape.primary_key.is_empty() {
            shape.primary_key = columns;
        }
        return;
    }
    // A partial unique index does not make its columns unique across the table.
    if kind.unique && !kind.partial {
        shape.unique.insert(columns.clone());
    }
    if !kind.constraint {
        shape.named_indexes.insert(
            name.to_owned(),
            IndexShape {
                unique: kind.unique,
                partial: kind.partial,
                columns,
            },
        );
    }
}

/// Each case proves one thing the checks must catch (it fails without the fix that added it)
/// and that the correct shape still passes.
#[cfg(test)]
mod tests {
    use sea_orm_migration::prelude::*;
    use sea_orm_migration::sea_orm::{
        ConnectOptions, ConnectionTrait, Database, DatabaseBackend, DatabaseConnection,
        EntityTrait, Schema,
    };

    use super::{
        CreateForgeTable, EntityTable, IDENTIFIER_LIMIT, assert_forge_identifiers,
        assert_schema_equals_entities, default, forge_identifiers,
    };

    /// `column VARCHAR(16) DEFAULT 'prod'`.
    mod mode {
        use sea_orm::entity::prelude::*;

        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "t_mode")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i64,
            #[sea_orm(column_type = "String(StringLen::N(16))", default_value = "prod")]
            pub mode: String,
        }

        #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
        pub enum Relation {}

        impl ActiveModelBehavior for ActiveModel {}
    }

    /// The same table with `DEFAULT 'prod::shadow'`.
    mod shadow_mode {
        use sea_orm::entity::prelude::*;

        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "t_mode")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i64,
            #[sea_orm(
                column_type = "String(StringLen::N(16))",
                default_value = "prod::shadow"
            )]
            pub mode: String,
        }

        #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
        pub enum Relation {}

        impl ActiveModelBehavior for ActiveModel {}
    }

    /// A composite primary key `(a, b)`.
    mod pair {
        use sea_orm::entity::prelude::*;

        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "t_pair")]
        pub struct Model {
            #[sea_orm(primary_key, auto_increment = false)]
            pub a: i64,
            #[sea_orm(primary_key, auto_increment = false)]
            pub b: i64,
        }

        #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
        pub enum Relation {}

        impl ActiveModelBehavior for ActiveModel {}
    }

    /// A table with a key column and a timestamp.
    mod keyed {
        use sea_orm::entity::prelude::*;

        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "t_keyed")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i64,
            #[sea_orm(column_type = "String(StringLen::N(64))")]
            pub ns: String,
            #[sea_orm(column_type = "String(StringLen::N(128))")]
            pub name: String,
            pub at: DateTimeUtc,
        }

        #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
        pub enum Relation {}

        impl ActiveModelBehavior for ActiveModel {}
    }

    /// An auto-increment key and a text default that spells the keyword.
    mod noted {
        use sea_orm::entity::prelude::*;

        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "t_noted")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i64,
            #[sea_orm(column_type = "Text", default_value = "AUTOINCREMENT")]
            pub note: String,
        }

        #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
        pub enum Relation {}

        impl ActiveModelBehavior for ActiveModel {}
    }

    async fn entity_table<E: EntityTrait>(db: &DatabaseConnection, entity: E) {
        db.execute(&Schema::new(db.get_database_backend()).create_table_from_entity(entity))
            .await
            .expect("entity table");
    }

    async fn run(db: &DatabaseConnection, sql: &str) {
        db.execute_unprepared(sql)
            .await
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
    }

    /// Whether the check rejects `migrated` against `tables`: it panics on a mismatch.
    async fn rejects(
        migrated: &DatabaseConnection,
        expected: &DatabaseConnection,
        tables: fn() -> Vec<EntityTable>,
    ) -> bool {
        let (migrated, expected) = (migrated.clone(), expected.clone());
        tokio::spawn(
            async move { assert_schema_equals_entities(&migrated, &expected, tables()).await },
        )
        .await
        .is_err_and(|error| error.is_panic())
    }

    /// Two empty `SQLite` databases: (migrated, expected).
    async fn sqlite_pair(
        directory: &aster_forge_test::temp::TestTempDir,
    ) -> [DatabaseConnection; 2] {
        let mut pair = Vec::new();
        for file in ["migrated.db", "expected.db"] {
            let mut options = ConnectOptions::new(aster_forge_test::temp::sqlite_database_url(
                directory.join(file),
            ));
            options.max_connections(1);
            pair.push(Database::connect(options).await.expect("sqlite"));
        }
        pair.try_into().expect("two connections")
    }

    #[test]
    fn a_double_colon_inside_a_literal_is_content() {
        for backend in [
            DatabaseBackend::Sqlite,
            DatabaseBackend::Postgres,
            DatabaseBackend::MySql,
        ] {
            assert_eq!(
                default(backend, Some("'prod::shadow'".to_owned()), "varchar"),
                Some("prod::shadow".to_owned()),
                "{backend:?}"
            );
        }
        assert_eq!(
            default(
                DatabaseBackend::Postgres,
                Some("'prod::shadow'::character varying".to_owned()),
                "varchar"
            ),
            Some("prod::shadow".to_owned())
        );
        assert_eq!(
            default(
                DatabaseBackend::Postgres,
                Some("'it''s'::text".to_owned()),
                "text"
            ),
            Some("it's".to_owned())
        );
        assert_eq!(
            default(
                DatabaseBackend::MySql,
                Some("prod::shadow".to_owned()),
                "varchar"
            ),
            Some("prod::shadow".to_owned())
        );
        assert_eq!(
            default(DatabaseBackend::Postgres, Some("0".to_owned()), "bigint"),
            Some("0".to_owned())
        );
        assert_eq!(
            default(
                DatabaseBackend::Postgres,
                Some("false".to_owned()),
                "boolean"
            ),
            Some("false".to_owned())
        );
    }

    #[tokio::test]
    async fn sqlite_defaults_differing_after_a_double_colon_are_refused() {
        let directory = aster_forge_test::temp::TestTempDir::new("schema-default");
        let [migrated, expected] = sqlite_pair(&directory).await;
        entity_table(&migrated, shadow_mode::Entity).await;
        assert!(
            rejects(&migrated, &expected, || vec![
                EntityTable::of::<mode::Entity>()
            ])
            .await
        );

        let directory = aster_forge_test::temp::TestTempDir::new("schema-default-ok");
        let [migrated, expected] = sqlite_pair(&directory).await;
        entity_table(&migrated, shadow_mode::Entity).await;
        assert!(
            !rejects(&migrated, &expected, || vec![EntityTable::of::<
                shadow_mode::Entity,
            >()])
            .await
        );
    }

    #[tokio::test]
    async fn sqlite_composite_primary_key_order_is_compared() {
        let directory = aster_forge_test::temp::TestTempDir::new("schema-pk");
        let [migrated, expected] = sqlite_pair(&directory).await;
        run(
            &migrated,
            "CREATE TABLE t_pair (a integer NOT NULL, b integer NOT NULL, PRIMARY KEY (b, a))",
        )
        .await;
        assert!(
            rejects(&migrated, &expected, || vec![
                EntityTable::of::<pair::Entity>()
            ])
            .await
        );

        let directory = aster_forge_test::temp::TestTempDir::new("schema-pk-ok");
        let [migrated, expected] = sqlite_pair(&directory).await;
        run(
            &migrated,
            "CREATE TABLE t_pair (a integer NOT NULL, b integer NOT NULL, PRIMARY KEY (a, b))",
        )
        .await;
        assert!(
            !rejects(&migrated, &expected, || vec![
                EntityTable::of::<pair::Entity>()
            ])
            .await
        );
    }

    fn keyed_unique() -> Vec<EntityTable> {
        vec![
            EntityTable::of::<keyed::Entity>().unique_index("idx_t_keyed_ns_name", &["ns", "name"]),
        ]
    }

    #[tokio::test]
    async fn sqlite_partial_index_does_not_pass_for_a_full_one() {
        let directory = aster_forge_test::temp::TestTempDir::new("schema-partial");
        let [migrated, expected] = sqlite_pair(&directory).await;
        entity_table(&migrated, keyed::Entity).await;
        run(
            &migrated,
            "CREATE UNIQUE INDEX idx_t_keyed_ns_name ON t_keyed (ns, name) WHERE ns <> 'excluded'",
        )
        .await;
        assert!(rejects(&migrated, &expected, keyed_unique).await);

        let directory = aster_forge_test::temp::TestTempDir::new("schema-partial-ok");
        let [migrated, expected] = sqlite_pair(&directory).await;
        entity_table(&migrated, keyed::Entity).await;
        run(
            &migrated,
            "CREATE UNIQUE INDEX idx_t_keyed_ns_name ON t_keyed (ns, name)",
        )
        .await;
        assert!(!rejects(&migrated, &expected, keyed_unique).await);
    }

    #[cfg(feature = "database-container-tests")]
    #[tokio::test]
    async fn postgres_timestamp_precision_is_compared() {
        use aster_forge_test::postgres::PostgresTestContainer;
        let container = PostgresTestContainer::start(&suite()).await;
        for (precision, refused) in [("0", true), ("6", false)] {
            let migrated_database = container.create_database(&unique("ts_migrated")).await;
            let expected_database = container.create_database(&unique("ts_expected")).await;
            let migrated = migrated_database.connect().await;
            let expected = expected_database.connect().await;
            entity_table(&migrated, keyed::Entity).await;
            run(
                &migrated,
                &format!(
                    "ALTER TABLE t_keyed ALTER COLUMN at TYPE timestamp({precision}) with time zone"
                ),
            )
            .await;
            assert_eq!(
                rejects(&migrated, &expected, || vec![EntityTable::of::<
                    keyed::Entity,
                >()])
                .await,
                refused,
                "timestamp({precision})"
            );
            migrated.close().await.expect("close");
            expected.close().await.expect("close");
            migrated_database.cleanup().await;
            expected_database.cleanup().await;
        }
    }

    #[tokio::test]
    async fn sqlite_generated_columns_are_compared() {
        let directory = aster_forge_test::temp::TestTempDir::new("schema-generated");
        let [migrated, expected] = sqlite_pair(&directory).await;
        entity_table(&migrated, keyed::Entity).await;
        run(
            &migrated,
            "ALTER TABLE t_keyed ADD COLUMN twice integer GENERATED ALWAYS AS (id * 2) VIRTUAL",
        )
        .await;
        assert!(
            rejects(&migrated, &expected, || vec![EntityTable::of::<
                keyed::Entity,
            >()])
            .await
        );

        let directory = aster_forge_test::temp::TestTempDir::new("schema-generated-ok");
        let [migrated, expected] = sqlite_pair(&directory).await;
        entity_table(&migrated, keyed::Entity).await;
        assert!(
            !rejects(&migrated, &expected, || vec![EntityTable::of::<
                keyed::Entity,
            >()])
            .await
        );
    }

    #[tokio::test]
    async fn sqlite_autoincrement_is_read_from_the_key_not_from_a_default() {
        let directory = aster_forge_test::temp::TestTempDir::new("schema-autoincrement");
        let [migrated, expected] = sqlite_pair(&directory).await;
        run(
            &migrated,
            "CREATE TABLE t_noted (id integer NOT NULL PRIMARY KEY, \
             note text NOT NULL DEFAULT 'AUTOINCREMENT')",
        )
        .await;
        assert!(
            rejects(&migrated, &expected, || vec![EntityTable::of::<
                noted::Entity,
            >()])
            .await
        );

        let directory = aster_forge_test::temp::TestTempDir::new("schema-autoincrement-ok");
        let [migrated, expected] = sqlite_pair(&directory).await;
        run(
            &migrated,
            "CREATE TABLE t_noted (id integer NOT NULL PRIMARY KEY AUTOINCREMENT, \
             note text NOT NULL DEFAULT 'AUTOINCREMENT')",
        )
        .await;
        assert!(
            !rejects(&migrated, &expected, || vec![EntityTable::of::<
                noted::Entity,
            >()])
            .await
        );
    }

    #[test]
    fn sql_words_skip_literals_quoted_names_and_comments() {
        assert_eq!(
            super::sql_words(
                "CREATE TABLE \"AUTOINCREMENT x\" (a integer, -- AUTOINCREMENT\n\
                 b text DEFAULT 'it''s AUTOINCREMENT' /* AUTOINCREMENT */, [AUTOINCREMENT] int, \
                 `AUTOINCREMENT` int) AUTOINCREMENT"
            ),
            [
                "CREATE",
                "TABLE",
                "a",
                "integer",
                "b",
                "text",
                "DEFAULT",
                "int",
                "int",
                "AUTOINCREMENT"
            ]
        );
    }

    #[cfg(feature = "database-container-tests")]
    fn keyed_name_unique() -> Vec<EntityTable> {
        vec![EntityTable::of::<keyed::Entity>().unique_index("idx_t_keyed_name", &["name"])]
    }

    #[cfg(feature = "database-container-tests")]
    #[tokio::test]
    async fn postgres_expression_index_keys_are_kept() {
        use aster_forge_test::postgres::PostgresTestContainer;
        let container = PostgresTestContainer::start(&suite()).await;
        for (columns, refused) in [("name, lower(ns)", true), ("name", false)] {
            let migrated_database = container.create_database(&unique("expr_migrated")).await;
            let expected_database = container.create_database(&unique("expr_expected")).await;
            let migrated = migrated_database.connect().await;
            let expected = expected_database.connect().await;
            entity_table(&migrated, keyed::Entity).await;
            run(
                &migrated,
                &format!("CREATE UNIQUE INDEX idx_t_keyed_name ON t_keyed ({columns})"),
            )
            .await;
            assert_eq!(
                rejects(&migrated, &expected, keyed_name_unique).await,
                refused,
                "index on ({columns})"
            );
            migrated.close().await.expect("close");
            expected.close().await.expect("close");
            migrated_database.cleanup().await;
            expected_database.cleanup().await;
        }
    }

    #[cfg(feature = "database-container-tests")]
    #[tokio::test]
    async fn mysql_timestamps_must_be_migrated_as_datetime_6() {
        use aster_forge_test::mysql::MysqlTestContainer;
        let container = MysqlTestContainer::start(&suite()).await;
        let root = Database::connect(container.root_url()).await.expect("root");
        for (kind, refused) in [("timestamp", true), ("datetime(6)", false)] {
            let names = [unique("ts_migrated"), unique("ts_expected")];
            for name in &names {
                container.remember_resource(name);
                run(&root, &format!("CREATE DATABASE `{name}`")).await;
            }
            let migrated = Database::connect(container.database_url(&names[0]))
                .await
                .expect("migrated");
            let expected = Database::connect(container.database_url(&names[1]))
                .await
                .expect("expected");
            entity_table(&migrated, keyed::Entity).await;
            run(
                &migrated,
                &format!("ALTER TABLE t_keyed MODIFY at {kind} NOT NULL"),
            )
            .await;
            assert_eq!(
                rejects(&migrated, &expected, || vec![EntityTable::of::<
                    keyed::Entity,
                >()])
                .await,
                refused,
                "at {kind}"
            );
            migrated.close().await.expect("close");
            expected.close().await.expect("close");
            for name in &names {
                run(&root, &format!("DROP DATABASE IF EXISTS `{name}`")).await;
                container.forget_resource(name);
            }
        }
        root.close().await.expect("close root");
    }

    #[cfg(feature = "database-container-tests")]
    fn keyed_name_index() -> Vec<EntityTable> {
        vec![EntityTable::of::<keyed::Entity>().index("idx_t_keyed_name", &["name"])]
    }

    #[cfg(feature = "database-container-tests")]
    #[tokio::test]
    async fn mysql_prefix_index_does_not_pass_for_a_full_one() {
        use aster_forge_test::mysql::MysqlTestContainer;
        let container = MysqlTestContainer::start(&suite()).await;
        let root = Database::connect(container.root_url()).await.expect("root");
        for (column, refused) in [("name(8)", true), ("name", false)] {
            let names = [unique("idx_migrated"), unique("idx_expected")];
            for name in &names {
                container.remember_resource(name);
                run(&root, &format!("CREATE DATABASE `{name}`")).await;
            }
            let migrated = Database::connect(container.database_url(&names[0]))
                .await
                .expect("migrated");
            let expected = Database::connect(container.database_url(&names[1]))
                .await
                .expect("expected");
            entity_table(&migrated, keyed::Entity).await;
            // As a migration creates it; only the index differs between the two cases.
            run(
                &migrated,
                "ALTER TABLE t_keyed MODIFY at datetime(6) NOT NULL",
            )
            .await;
            run(
                &migrated,
                &format!("CREATE INDEX idx_t_keyed_name ON t_keyed ({column})"),
            )
            .await;
            assert_eq!(
                rejects(&migrated, &expected, keyed_name_index).await,
                refused,
                "index on {column}"
            );
            migrated.close().await.expect("close");
            expected.close().await.expect("close");
            for name in &names {
                run(&root, &format!("DROP DATABASE IF EXISTS `{name}`")).await;
                container.forget_resource(name);
            }
        }
        root.close().await.expect("close root");
    }

    #[cfg(feature = "database-container-tests")]
    fn suite() -> aster_forge_test::suite::TestContainerSuite {
        aster_forge_test::suite::TestContainerSuite::new("aster-forge-db-migration-test-support")
    }

    #[cfg(feature = "database-container-tests")]
    fn unique(prefix: &str) -> String {
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        format!(
            "{prefix}_{}_{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )
    }

    // --- Identifiers ---------------------------------------------------------------------------

    /// 58 bytes: `<table>_pkey` is exactly 63.
    const LONG_TABLE: &str = "aster_forge_0123456789012345678901234567890123456789012345";
    /// 40 bytes.
    const MID_TABLE: &str = "aster_forge_0123456789012345678901234567";

    fn without_serial(_: DatabaseBackend) -> TableCreateStatement {
        Table::create()
            .table(Alias::new(LONG_TABLE))
            .col(
                ColumnDef::new(Alias::new("k"))
                    .string_len(8)
                    .not_null()
                    .primary_key(),
            )
            .to_owned()
    }

    fn with_long_serial(_: DatabaseBackend) -> TableCreateStatement {
        Table::create()
            .table(Alias::new(MID_TABLE))
            .col(
                ColumnDef::new(Alias::new("row_identifier_value"))
                    .big_integer()
                    .not_null()
                    .auto_increment()
                    .primary_key(),
            )
            .to_owned()
    }

    fn with_quoted_default(_: DatabaseBackend) -> TableCreateStatement {
        Table::create()
            .table(Alias::new("aster_forge_quoted"))
            .col(
                ColumnDef::new(Alias::new("id"))
                    .big_integer()
                    .not_null()
                    .primary_key(),
            )
            .col(
                ColumnDef::new(Alias::new("note"))
                    .string_len(255)
                    .not_null()
                    .default(format!("\"{}\"", "x".repeat(70))),
            )
            .to_owned()
    }

    fn with_long_inline_index(_: DatabaseBackend) -> TableCreateStatement {
        Table::create()
            .table(Alias::new("aster_forge_inline"))
            .col(
                ColumnDef::new(Alias::new("id"))
                    .big_integer()
                    .not_null()
                    .primary_key(),
            )
            .col(ColumnDef::new(Alias::new("k")).string_len(8).not_null())
            .index(
                Index::create()
                    .name(format!("idx_aster_forge_inline_{}", "k".repeat(41)))
                    .col(Alias::new("k"))
                    .unique(),
            )
            .to_owned()
    }

    fn no_indexes() -> Vec<(&'static str, IndexCreateStatement)> {
        Vec::new()
    }

    #[test]
    fn identifier_limits_follow_the_sequence_postgres_derives() {
        assert_eq!(LONG_TABLE.len() + "_pkey".len(), IDENTIFIER_LIMIT);
        // No auto-increment column: no sequence, and the 63-byte primary key name fits.
        let names = forge_identifiers(&CreateForgeTable::new(
            "m1",
            LONG_TABLE,
            without_serial,
            no_indexes,
        ));
        assert!(
            !names.iter().any(|name| name.ends_with("_seq")),
            "{names:?}"
        );
        assert_forge_identifiers(&CreateForgeTable::new(
            "m1",
            LONG_TABLE,
            without_serial,
            no_indexes,
        ));

        // The sequence is named after the real column: 40 + 1 + 20 + 4 = 65 bytes.
        let serial = CreateForgeTable::new("m1", MID_TABLE, with_long_serial, no_indexes);
        let sequence = format!("{MID_TABLE}_row_identifier_value_seq");
        assert_eq!(sequence.len(), 65);
        assert!(forge_identifiers(&serial).contains(&sequence));
        assert!(
            std::panic::catch_unwind(|| assert_forge_identifiers(&serial)).is_err(),
            "{sequence} is over the limit"
        );
    }

    #[test]
    fn indexes_declared_inside_the_create_statement_are_checked() {
        let entry = CreateForgeTable::new(
            "m1",
            "aster_forge_inline",
            with_long_inline_index,
            no_indexes,
        );
        let long = format!("idx_aster_forge_inline_{}", "k".repeat(41));
        assert_eq!(long.len(), 64);
        assert!(forge_identifiers(&entry).contains(&long));
        assert!(
            std::panic::catch_unwind(|| assert_forge_identifiers(&entry)).is_err(),
            "{long} is over the limit"
        );
    }

    #[test]
    fn a_quoted_string_in_a_default_is_not_an_identifier() {
        let entry =
            CreateForgeTable::new("m1", "aster_forge_quoted", with_quoted_default, no_indexes);
        let names = forge_identifiers(&entry);
        assert!(names.iter().all(|name| !name.contains("xxx")), "{names:?}");
        assert_forge_identifiers(&entry);
    }
}
