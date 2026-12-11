//! [`AddForgeColumns`]: a Forge entry that adds columns and indexes to an existing table, and
//! cannot express anything but an expand step.

use sea_orm_migration::async_trait::async_trait;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{DatabaseBackend, Value};

use super::{ForgeIndex, ForgeTableName};

/// A Forge entry that adds columns and non-unique indexes to an existing Forge table, from frozen
/// DDL in the entry's own module, like [`crate::CreateForgeTable`]:
///
/// ```ignore
/// pub(super) const ENTRY: AddForgeColumns = AddForgeColumns::new(
///     "m20270110_000002_mail_outbox_origin",
///     ForgeTableName::new(names::TABLE),
///     columns,
///     &[ForgeIndex::new(names::ORIGIN_INDEX, &[names::ORIGIN_ID])],
/// );
///
/// fn columns(backend: DatabaseBackend) -> Vec<AddedColumn> {
///     vec![AddedColumn::nullable(names::ORIGIN_ID, ColumnType::String(StringLen::N(64)))]
/// }
/// ```
///
/// The table and index names are checked as the entry constant is evaluated, at compile time
/// ([`ForgeTableName`], [`ForgeIndex`]).
///
/// **Expand-only by construction**, so a rolling deploy can run old and new binaries on one
/// database: a column is nullable or `NOT NULL` with a constant default ([`AddedColumn`]), an
/// index is never unique (a [`ForgeIndex::unique`] index fails the build: a unique index over
/// existing rows can fail on old data or reject an old writer's insert), and nothing drops,
/// renames or retypes. A contract step
/// is a different entry type, added when first needed. `testing::assert_expand_only` checks
/// the rendered DDL as well.
///
/// Each step is idempotent: a column is added only when the table lacks it and an index only when
/// no index of its name exists (`MySQL` has neither `ADD COLUMN IF NOT EXISTS` nor transactional
/// DDL), so a rerun after an interrupted first run completes the entry.
#[derive(Clone, Copy)]
pub struct AddForgeColumns {
    name: &'static str,
    table: ForgeTableName,
    columns: fn(DatabaseBackend) -> Vec<AddedColumn>,
    indexes: &'static [ForgeIndex],
}

impl AddForgeColumns {
    /// The entry `name` (persistent once released), adding `columns` to `table`, in order, and
    /// then `indexes`.
    ///
    /// # Panics
    ///
    /// When an index is unique: a compile error in a `const` item.
    ///
    /// ```compile_fail,E0080
    /// use aster_forge_db_migration::{AddForgeColumns, AddedColumn, ForgeIndex, ForgeTableName};
    /// use sea_orm_migration::sea_orm::DatabaseBackend;
    ///
    /// fn columns(_: DatabaseBackend) -> Vec<AddedColumn> {
    ///     Vec::new()
    /// }
    ///
    /// const ENTRY: AddForgeColumns = AddForgeColumns::new(
    ///     "m1",
    ///     ForgeTableName::new("aster_forge_t"),
    ///     columns,
    ///     &[ForgeIndex::new("idx_aster_forge_t_origin", &["origin"]).unique()],
    /// );
    /// ```
    #[must_use]
    pub const fn new(
        name: &'static str,
        table: ForgeTableName,
        columns: fn(DatabaseBackend) -> Vec<AddedColumn>,
        indexes: &'static [ForgeIndex],
    ) -> Self {
        let mut rest = indexes;
        while let [index, tail @ ..] = rest {
            assert!(
                !index.is_unique(),
                "an AddForgeColumns index is never unique"
            );
            rest = tail;
        }
        Self {
            name,
            table,
            columns,
            indexes,
        }
    }

    /// The table the entry changes.
    #[must_use]
    pub const fn table(&self) -> &'static str {
        self.table.as_str()
    }

    /// The columns the entry adds on `backend`.
    #[must_use]
    pub fn columns(&self, backend: DatabaseBackend) -> Vec<AddedColumn> {
        (self.columns)(backend)
    }

    /// The indexes the entry adds, in order.
    #[must_use]
    pub const fn indexes(&self) -> &'static [ForgeIndex] {
        self.indexes
    }

    /// The `ALTER TABLE … ADD COLUMN` statement for `column`.
    #[must_use]
    pub fn add_column_statement(&self, column: &AddedColumn) -> TableAlterStatement {
        Table::alter()
            .table(Alias::new(self.table()))
            .add_column(column.definition.clone())
            .to_owned()
    }

    /// The `CREATE INDEX` statement for `index` (`IF NOT EXISTS` where the backend has it).
    #[must_use]
    pub fn index_statement(&self, index: &ForgeIndex) -> IndexCreateStatement {
        index.statement(self.table)
    }
}

/// A column an [`AddForgeColumns`] entry adds. Only an expand-safe column can be built: nullable,
/// or `NOT NULL` with a constant default an old writer's insert falls back to. No constructor
/// makes a column unique, a primary key or auto-increment:
///
/// ```compile_fail,E0599
/// use aster_forge_db_migration::AddedColumn;
/// use sea_orm_migration::prelude::ColumnType;
///
/// AddedColumn::nullable("origin", ColumnType::Text).not_null();
/// ```
///
/// `kind` may come from a [`crate::ddl`] type helper ([`crate::ddl::timestamp_type`],
/// [`crate::ddl::binary_key_type`]) where a backend needs its own type.
#[derive(Clone, Debug)]
pub struct AddedColumn {
    name: &'static str,
    definition: ColumnDef,
}

impl AddedColumn {
    /// A nullable column `name` of type `kind`: existing rows and old writers leave it `NULL`.
    #[must_use]
    pub fn nullable(name: &'static str, kind: ColumnType) -> Self {
        Self::of(name, kind, |definition| {
            definition.null();
        })
    }

    /// A `NOT NULL` column `name` of type `kind` with the constant `default`: existing rows get it,
    /// and an old writer's insert, which does not name the column, falls back to it. `SQLite` only
    /// adds a `NOT NULL` column with a constant, non-null default; `MySQL` gives `TEXT` and `BLOB`
    /// columns no literal default, so use a `varchar` there.
    #[must_use]
    pub fn with_default(name: &'static str, kind: ColumnType, default: impl Into<Value>) -> Self {
        let default = default.into();
        Self::of(name, kind, move |definition| {
            definition.not_null().default(default);
        })
    }

    fn of(name: &'static str, kind: ColumnType, constrain: impl FnOnce(&mut ColumnDef)) -> Self {
        let mut definition = ColumnDef::new_with_type(Alias::new(name), kind);
        constrain(&mut definition);
        Self { name, definition }
    }

    /// The column's name.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// The column definition as it is added.
    #[must_use]
    pub const fn definition(&self) -> &ColumnDef {
        &self.definition
    }
}

impl MigrationName for AddForgeColumns {
    fn name(&self) -> &str {
        self.name
    }
}

#[async_trait]
impl MigrationTrait for AddForgeColumns {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // One statement per column, each skipped when the table already has it: a rerun after an
        // interrupted first run adds only what is missing.
        for column in self.columns(manager.get_database_backend()) {
            if !manager.has_column(self.table(), column.name).await? {
                manager
                    .alter_table(self.add_column_statement(&column))
                    .await?;
            }
        }
        for index in self.indexes {
            if !manager.has_index(self.table(), index.name()).await? {
                manager.create_index(self.index_statement(index)).await?;
            }
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for index in self.indexes {
            if manager.has_index(self.table(), index.name()).await? {
                manager
                    .drop_index(
                        Index::drop()
                            .name(index.name())
                            .table(Alias::new(self.table()))
                            .to_owned(),
                    )
                    .await?;
            }
        }
        for column in self.columns(manager.get_database_backend()).iter().rev() {
            if manager.has_column(self.table(), column.name).await? {
                manager
                    .alter_table(
                        Table::alter()
                            .table(Alias::new(self.table()))
                            .drop_column(Alias::new(column.name))
                            .to_owned(),
                    )
                    .await?;
            }
        }
        Ok(())
    }
}
