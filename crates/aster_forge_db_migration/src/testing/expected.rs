//! The expected side of [`super::assert_schema_equals_entities`]: an entity's create statement
//! with the declarations of [`EntityTable`] applied, built here as a statement before any server
//! sees it (never by editing captured text).

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use std::collections::BTreeSet;

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::sea_query::{Check, ColumnSpec};
use sea_orm_migration::sea_orm::{DatabaseBackend, EntityTrait, Schema};

use crate::ForgeForeignKey;

/// One table as its entity describes it, plus what the entity cannot express and its migration
/// entries create: named indexes, byte-wise key columns, large text columns (`mediumtext` on
/// `MySQL`), foreign keys to tables whose entity another crate keeps private, and named check
/// constraints.
///
/// ```ignore
/// EntityTable::of::<entity::Entity>()
///     .index(names::CREATED_AT_INDEX, &[names::CREATED_AT])
///     .unique_index(names::KEY_INDEX, &[names::KEY])
///     .binary_key(names::KEY)
/// ```
///
/// A column the entity marks `#[sea_orm(unique)]` must have its unique index declared (one column,
/// [`EntityTable::unique_index`]): migrations create unique keys as named indexes, so the expected
/// side drops the column constraint and creates the declared index instead.
#[must_use = "pass it to assert_schema_equals_entities"]
pub struct EntityTable {
    pub(super) table: &'static str,
    create: fn(DatabaseBackend) -> TableCreateStatement,
    pub(super) indexes: Vec<DeclaredIndex>,
    binary_keys: BTreeSet<&'static str>,
    large_texts: BTreeSet<&'static str>,
    foreign_keys: Vec<ForgeForeignKey>,
    checks: Vec<Check>,
}

pub(super) use crate::forge::identifier::Uniqueness;

/// The uniqueness of a column `spec` (sea-query keeps it as a flag).
const fn uniqueness_of(spec: &ColumnSpec) -> Uniqueness {
    if spec.unique {
        Uniqueness::Unique
    } else {
        Uniqueness::NotUnique
    }
}

/// A named index a migration creates.
pub(super) struct DeclaredIndex {
    pub(super) name: &'static str,
    pub(super) uniqueness: Uniqueness,
    pub(super) columns: Vec<&'static str>,
}

impl EntityTable {
    /// The table of entity `E`, without declarations yet.
    pub fn of<E: EntityTrait>() -> Self {
        Self {
            table: E::default().table_name(),
            create: create_from_entity::<E>,
            indexes: Vec::new(),
            binary_keys: BTreeSet::new(),
            large_texts: BTreeSet::new(),
            foreign_keys: Vec::new(),
            checks: Vec::new(),
        }
    }

    /// Declares a non-unique index `name` on `columns`, in order.
    pub fn index(self, name: &'static str, columns: &[&'static str]) -> Self {
        self.declare(name, Uniqueness::NotUnique, columns)
    }

    /// Declares a unique index `name` on `columns`, in order.
    pub fn unique_index(self, name: &'static str, columns: &[&'static str]) -> Self {
        self.declare(name, Uniqueness::Unique, columns)
    }

    /// Declares that the migration creates `column` with [`crate::ddl::binary_key`]: compared and
    /// ordered byte for byte, which is the `utf8mb4_0900_bin` collation on `MySQL` and `"C"` on
    /// `PostgreSQL`, neither of which the entity can express.
    /// The entity's column must be a `varchar` (`String(StringLen::N(_))`).
    pub fn binary_key(mut self, column: &'static str) -> Self {
        self.binary_keys.insert(column);
        self
    }

    /// Declares that the migration creates `column` with [`crate::ddl::large_text`]: `mediumtext`
    /// on `MySQL`, which the entity cannot express. The entity's column must be `Text`.
    pub fn large_text(mut self, column: &'static str) -> Self {
        self.large_texts.insert(column);
        self
    }

    /// Declares that the migration creates the foreign key `key`. The parent table must exist when
    /// the expected table is created: declare it first, or pass its domain's set as `forge`.
    pub fn foreign_key(mut self, key: ForgeForeignKey) -> Self {
        self.foreign_keys.push(key);
        self
    }

    /// Declares that the migration creates the check constraint `check`: pass the migration's
    /// own value (`Check::named`), so both sides render the same expression.
    pub fn check(mut self, check: Check) -> Self {
        self.checks.push(check);
        self
    }

    fn declare(
        mut self,
        name: &'static str,
        uniqueness: Uniqueness,
        columns: &[&'static str],
    ) -> Self {
        self.indexes.push(DeclaredIndex {
            name,
            uniqueness,
            columns: columns.to_vec(),
        });
        self
    }

    /// The entity's create statement for `backend` with the declarations applied.
    ///
    /// # Panics
    ///
    /// When a declaration does not fit the entity, or the entity uses something this rebuild
    /// cannot reproduce (it is checked against the entity's own statement).
    pub(super) fn create_statement(&self, backend: DatabaseBackend) -> TableCreateStatement {
        let entity = (self.create)(backend);
        let table = self.table;
        // The rebuild without declarations must render exactly as the entity's statement: anything
        // it cannot carry over fails here instead of silently disappearing.
        let plain = rebuild(&entity, |column| {
            let spec = column.get_column_spec();
            with_spec(
                &column.get_column_name(),
                column.get_column_type().cloned(),
                spec,
                uniqueness_of(spec),
            )
        });
        assert_eq!(
            render(&plain, backend),
            render(&entity, backend),
            "{table}: the schema check cannot rebuild this entity's create statement"
        );
        let columns: Vec<String> = entity
            .get_columns()
            .iter()
            .map(ColumnDef::get_column_name)
            .collect();
        for text in &self.large_texts {
            assert!(
                columns.iter().any(|column| column == text),
                "{table}: large_text({text}) names no entity column"
            );
        }
        for key in &self.binary_keys {
            assert!(
                columns.iter().any(|column| column == key),
                "{table}: binary_key({key}) names no entity column"
            );
        }
        for index in &self.indexes {
            for column in &index.columns {
                assert!(
                    columns.iter().any(|name| name == column),
                    "{table}: index {} names {column}, which is no entity column",
                    index.name
                );
            }
        }
        let mut statement = rebuild(&entity, |column| self.declared(column, backend));
        for key in &self.foreign_keys {
            assert!(
                columns.iter().any(|column| column == key.column()),
                "{table}: foreign key {} names {}, which is no entity column",
                key.name(),
                key.column()
            );
            statement.foreign_key(&mut key.statement(table));
        }
        for check in &self.checks {
            statement.check(check.clone());
        }
        statement
    }

    /// `column` with the declarations applied: its unique constraint replaced by the declared
    /// index; on `MySQL` an entity timestamp created as `datetime(6)`, a declared large text as
    /// `mediumtext`, and a declared binary key with the byte-wise collation.
    fn declared(&self, column: &ColumnDef, backend: DatabaseBackend) -> ColumnDef {
        let table = self.table;
        let name = column.get_column_name();
        let mut kind = column.get_column_type().cloned();
        if backend == DatabaseBackend::MySql {
            // The one accepted type pair. sea-query renders an entity `DateTimeUtc` on MySQL as
            // `timestamp` without precision (whole seconds, ends in 2038), and an entity attribute
            // has one column type for every backend, so the entity cannot say `datetime(6)`
            // without breaking PostgreSQL and SQLite. The migrations create `datetime(6)`
            // (microseconds, no 2038 limit), so the expected side expects exactly that, and a
            // migrated plain `timestamp` or `datetime` still fails. The same gap is why entities
            // never create tables: a table built from an entity would be wrong on MySQL.
            if matches!(
                kind,
                Some(ColumnType::Timestamp | ColumnType::TimestampWithTimeZone)
            ) {
                kind = Some(ColumnType::custom("datetime(6)"));
            }
        }
        if self.binary_keys.contains(name.as_str()) {
            let Some(ColumnType::String(StringLen::N(length))) = kind else {
                panic!("{table}: binary_key({name}) is a {kind:?} column, not a varchar");
            };
            kind = Some(crate::ddl::binary_key_type(backend, length));
        }
        if self.large_texts.contains(name.as_str()) {
            assert!(
                matches!(kind, Some(ColumnType::Text)),
                "{table}: large_text({name}) is a {kind:?} column, not a text"
            );
            kind = Some(crate::ddl::large_text_type(backend));
        }
        if uniqueness_of(column.get_column_spec()) == Uniqueness::Unique {
            assert!(
                self.indexes.iter().any(|index| {
                    index.uniqueness == Uniqueness::Unique && index.columns == [name.as_str()]
                }),
                "{table}: the entity makes {name} unique; declare the migration's index with \
                 unique_index(<name>, &[\"{name}\"])"
            );
        }
        with_spec(&name, kind, column.get_column_spec(), Uniqueness::NotUnique)
    }
}

/// The entity's own create statement: the expected side of the comparison, executed only on the
/// scratch `expected` database of [`super::assert_schema_equals_entities`]. Real tables, in tests
/// too, come only from their migration entries (#177).
#[expect(
    clippy::disallowed_methods,
    reason = "the schema-equals-entity check compares entity DDL with the migrated schema by \
              design; it creates the expected table on a scratch database, never a real one"
)]
fn create_from_entity<E: EntityTrait>(backend: DatabaseBackend) -> TableCreateStatement {
    Schema::new(backend).create_table_from_entity(E::default())
}

/// `entity` with each column replaced by `column(…)`, and its indexes and foreign keys.
fn rebuild(
    entity: &TableCreateStatement,
    mut column: impl FnMut(&ColumnDef) -> ColumnDef,
) -> TableCreateStatement {
    let mut statement = Table::create();
    if let Some(table) = entity.get_table_name() {
        statement.table(table.clone());
    }
    for definition in entity.get_columns() {
        statement.col(column(definition));
    }
    for index in entity.get_indexes() {
        let mut index = index.clone();
        if index.is_primary_key() {
            statement.primary_key(&mut index);
        } else {
            statement.index(&mut index);
        }
    }
    for foreign_key in entity.get_foreign_key_create_stmts() {
        statement.foreign_key(&mut foreign_key.clone());
    }
    statement
}

/// A column named `name` of `kind` with `spec`; `uniqueness` decides whether its unique constraint
/// is kept. Every field of [`ColumnSpec`] is handled: a field sea-query adds fails to compile here.
fn with_spec(
    name: &str,
    kind: Option<ColumnType>,
    spec: &ColumnSpec,
    uniqueness: Uniqueness,
) -> ColumnDef {
    let ColumnSpec {
        nullable,
        default,
        auto_increment,
        unique: _,
        primary_key,
        check,
        generated,
        extra,
        comment,
        using,
    } = spec.clone();
    let mut column = match kind {
        Some(kind) => ColumnDef::new_with_type(Alias::new(name), kind),
        None => ColumnDef::new(Alias::new(name)),
    };
    match nullable {
        Some(true) => {
            column.null();
        }
        Some(false) => {
            column.not_null();
        }
        None => {}
    }
    if let Some(default) = default {
        column.default(default);
    }
    if auto_increment {
        column.auto_increment();
    }
    if uniqueness == Uniqueness::Unique {
        column.unique_key();
    }
    if primary_key {
        column.primary_key();
    }
    if let Some(check) = check {
        column.check(check);
    }
    if let Some(generated) = generated {
        column.generated(generated.expr, generated.stored);
    }
    if let Some(extra) = extra {
        column.extra(extra);
    }
    if let Some(comment) = comment {
        column.comment(comment);
    }
    if let Some(using) = using {
        column.using(using);
    }
    column
}

pub(super) fn render(statement: &TableCreateStatement, backend: DatabaseBackend) -> String {
    match backend {
        DatabaseBackend::Postgres => statement.to_string(PostgresQueryBuilder),
        DatabaseBackend::MySql => statement.to_string(MysqlQueryBuilder),
        _ => statement.to_string(SqliteQueryBuilder),
    }
}
