//! [`NameKeyColumns`] (feature `name-key`): a product migration that fills the 16-byte name key
//! column ([`aster_forge_validation::name_key`]) of existing rows, after a preflight that refuses
//! while rows share a key within their scope.

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::transaction::{InTransaction, with_transaction};
use sea_orm_migration::prelude::{Expr, SchemaManager};
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend};

use crate::PreflightConnection;
use crate::product::plain_identifier::is_plain_identifier;
use plan::StoredKeys;

mod error;
mod plan;
mod sql;
#[cfg(test)]
mod tests;

pub use error::{NameKeyCollision, NameKeyColumnsError, NameKeyRefusal, NamedRow};

/// The tables whose name key columns a product fills, in one call from its migrations: every
/// table whose names become unique by key belongs in the same call, so one refusal lists every
/// conflict at once.
///
/// ```ignore
/// // AsterDrive: file and folder names are unique per folder of a personal or team space, among
/// // live rows (the expressions of the unique index besides the key).
/// fn live_names() -> NameKeyColumns {
///     let space_kind = Expr::case(Expr::col("team_id").is_null(), 0).finally(1);
///     let space = Expr::case(Expr::col("team_id").is_null(), Expr::col("owner_user_id"))
///         .finally(Expr::col("team_id"));
///     let live = Expr::case(Expr::col("deleted_at").is_null(), 1).finally(Expr::null());
///     NameKeyColumns::new()
///         .table(
///             NameKeyTable::new("files", "id", "name", "name_key")
///                 .scope(space_kind.clone())
///                 .scope(space.clone())
///                 .scope(Expr::col("folder_id").if_null(0))
///                 .scope(live.clone()),
///         )
///         .table(
///             NameKeyTable::new("folders", "id", "name", "name_key")
///                 .scope(space_kind)
///                 .scope(space)
///                 .scope(Expr::col("parent_id").if_null(0))
///                 .scope(live),
///         )
/// }
///
/// // The product's upgrade preflight (`MigrationLockOptions::with_preflight`), before any
/// // change, while the migration that adds the keys is pending:
/// if let Some(refused) = live_names().check(&db).await? {
///     refusal.push(refused);
/// }
/// // That migration, after adding the nullable `name_key` columns (`ddl::name_key`), before
/// // making them NOT NULL and swapping the unique indexes:
/// live_names().fill(manager).await?;
/// ```
///
/// A table's rows are identified by an integer `id` column; `name` holds the names as users
/// wrote them, `key` the 16-byte keys. The **scope** is the rest of the unique index the key
/// joins: integer expressions (columns, `CASE`, `COALESCE`), in any order. Two rows conflict when
/// their keys are equal and every scope expression is equal and not `NULL`; a row with a `NULL`
/// scope value or a `NULL` name conflicts with nothing, as in a unique index (`NULL`s are
/// distinct there on every backend). A table without scope expressions is one scope: names
/// unique across the table (`AsterYggdrasil`'s player names).
///
/// [`Self::check`] reads every row, computes every key, and returns a [`NameKeyRefusal`] listing
/// every group of rows that share a key within a scope (their ids, scope and stored names), when
/// there is one. It changes nothing and needs no key column. It takes a [`PreflightConnection`]:
/// a product runs it in its upgrade preflight
/// ([`MigrationLockOptions::with_preflight`](crate::MigrationLockOptions::with_preflight)),
/// under the migration lock before any Forge entry or product migration runs, so a refusal
/// leaves the database as it was on every backend, `MySQL` included. Nothing is renamed
/// automatically: the operator renames the listed rows with the old version and starts again.
///
/// [`Self::fill`] does the same in one transaction that holds writers off
/// (`LOCK TABLE ... IN SHARE ROW EXCLUSIVE MODE` of every table on `PostgreSQL`, inserts
/// included; `SELECT ... FOR UPDATE` of every row on `MySQL`, which holds off updates and deletes
/// of the rows it read but not inserts, see below; `BEGIN IMMEDIATE` on `SQLite`), and then writes the key of every row
/// whose stored key differs, in statements of as many rows as the backend's bind limit allows
/// (an update joined with a `VALUES` list of ids and keys, so the id column needs an index). A
/// refusal or a failed statement rolls everything back. Idempotent: a rerun finds every key in
/// place and writes nothing; it also repairs keys written by another folding.
///
/// Both read the rows in pages of 10,000 ordered by id (so the id column needs an index) and
/// keep, per row, only its key, id and scope values: about `32 + 8 × scope` bytes, plus the
/// writes `fill` collects (32 bytes per row whose key differs). A table of a million rows with
/// four scope expressions holds about 64 MB, up to twice that while a vector grows; the names are
/// read only for the rows of a group.
///
/// On `MySQL` the `FOR UPDATE` reads lock the rows they read and nothing more: `fill` runs in a
/// Forge write transaction, at `READ COMMITTED` (#799), so no gap lock holds inserts off, and a
/// writer outside the stopped product can still insert during `fill`. The product's instances
/// must be stopped, as for every step before the unique index exists.
///
/// The scope must be exactly the rest of the unique index the product creates after `fill`, in
/// meaning: an expression that differs (`folder_id` here, `COALESCE(folder_id, 0)` in the
/// index) lets `check` pass rows the index then refuses, after the schema already changed. Scope
/// expressions are integers; a text or decimal expression is cast and can merge distinct
/// scopes, so a refusal may list rows that do not collide. A product's migration test therefore
/// runs `check`, `fill` and its own index creation on fixtures with duplicates at the root,
/// in folders and in the trash, and expects the refusal to list them before anything changes.
///
/// A product that must report other conflicts in the same upgrade (usernames that collide once
/// lowercased) runs every check in the same preflight and pushes every refusal into its one
/// [`PreflightRefusal`](crate::PreflightRefusal), rather than stopping at the first.
///
/// The stored names may be different spellings of one name, so the unique index on the key can
/// only be built after `fill`; until then the product's instances must be stopped, since an old
/// instance writes no key.
#[derive(Clone, Debug, Default)]
pub struct NameKeyColumns {
    tables: Vec<NameKeyTable>,
}

/// One table of a [`NameKeyColumns`] call.
#[derive(Clone, Debug)]
pub struct NameKeyTable {
    table: &'static str,
    id: &'static str,
    name: &'static str,
    key: &'static str,
    scope: Vec<Expr>,
}

/// What [`NameKeyColumns::fill`] changed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NameKeyFill {
    /// Rows, across the tables, whose key this run wrote.
    pub written_rows: u64,
}

impl NameKeyTable {
    /// The table `table`, its rows identified by the integer column `id`, the names in `name`
    /// and their keys in `key`. Add the scope with [`Self::scope`].
    #[must_use]
    pub const fn new(
        table: &'static str,
        id: &'static str,
        name: &'static str,
        key: &'static str,
    ) -> Self {
        Self {
            table,
            id,
            name,
            key,
            scope: Vec::new(),
        }
    }

    /// Adds an integer expression of the unique index the key joins (see [`NameKeyColumns`]).
    #[must_use]
    pub fn scope(mut self, expression: impl Into<Expr>) -> Self {
        self.scope.push(expression.into());
        self
    }

    /// The check's collisions: the groups with the stored names of their rows, read without
    /// locks.
    async fn collisions<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
        groups: Vec<plan::Group>,
    ) -> Result<Vec<NameKeyCollision>, NameKeyColumnsError> {
        let ids = group_ids(&groups);
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let names = self.names(db, backend, &ids).await?;
        Ok(self.named(groups, names))
    }

    /// The fill's collisions, in its transaction (the names read `FOR UPDATE` on `MySQL`).
    async fn collisions_for_fill(
        &self,
        txn: &impl InTransaction,
        backend: DatabaseBackend,
        groups: Vec<plan::Group>,
    ) -> Result<Vec<NameKeyCollision>, NameKeyColumnsError> {
        let ids = group_ids(&groups);
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let names = self.names_for_fill(txn, backend, &ids).await?;
        Ok(self.named(groups, names))
    }

    /// The groups with their rows' stored names.
    fn named(
        &self,
        groups: Vec<plan::Group>,
        mut names: std::collections::BTreeMap<i64, String>,
    ) -> Vec<NameKeyCollision> {
        groups
            .into_iter()
            .map(|group| NameKeyCollision {
                table: self.table,
                scope: group.scope,
                rows: group
                    .ids
                    .into_iter()
                    .map(|id| NamedRow {
                        id,
                        name: names.remove(&id).unwrap_or_default(),
                    })
                    .collect(),
            })
            .collect()
    }
}

/// The ids of every group's rows.
fn group_ids(groups: &[plan::Group]) -> Vec<i64> {
    groups
        .iter()
        .flat_map(|group| group.ids.iter().copied())
        .collect()
}

impl NameKeyColumns {
    /// No table yet; add them with [`Self::table`].
    #[must_use]
    pub const fn new() -> Self {
        Self { tables: Vec::new() }
    }

    /// Adds a table.
    #[must_use]
    pub fn table(mut self, table: NameKeyTable) -> Self {
        self.tables.push(table);
        self
    }

    /// The preflight check, for the product's upgrade preflight: checks the names, that every
    /// table and its `id` and `name` columns exist, and whether rows share a key within a scope,
    /// without changing anything or needing the key column. `Some` lists every such group. Rows
    /// are read without locks: [`Self::fill`] checks again under its locks.
    ///
    /// # Errors
    ///
    /// [`NameKeyColumnsError::InvalidName`], [`NameKeyColumnsError::NoTables`],
    /// [`NameKeyColumnsError::DuplicateTable`] and [`NameKeyColumnsError::DuplicateColumn`]
    /// before any database access; [`NameKeyColumnsError::TableMissing`] and
    /// [`NameKeyColumnsError::ColumnMissing`] from the catalog;
    /// [`NameKeyColumnsError::IdNotUnique`] from the rows; [`NameKeyColumnsError::Database`]
    /// when a statement fails.
    pub async fn check(
        &self,
        db: &PreflightConnection<'_>,
    ) -> Result<Option<NameKeyRefusal>, NameKeyColumnsError> {
        let db = db.executor();
        self.prepare(
            &SchemaManager::new(crate::forge::reborrow(db)),
            StoredKeys::Skipped,
        )
        .await?;
        let backend = db.get_database_backend();
        let mut collisions = Vec::new();
        for table in &self.tables {
            let (groups, _) = table.plan(db, backend).await?.finish();
            collisions.extend(table.collisions(db, backend, groups).await?);
        }
        Ok((!collisions.is_empty()).then_some(NameKeyRefusal { collisions }))
    }

    /// Fills the key column of every table as the type describes, in one transaction.
    ///
    /// # Errors
    ///
    /// As [`Self::check`], and [`NameKeyColumnsError::ColumnMissing`] for a missing key column.
    /// Every error leaves the keys as they were.
    pub async fn fill(
        &self,
        manager: &SchemaManager<'_>,
    ) -> Result<NameKeyFill, NameKeyColumnsError> {
        self.prepare(manager, StoredKeys::Read).await?;
        let db = manager.get_connection();
        let backend = manager.get_database_backend();
        let written_rows = with_transaction(db, async |txn| {
            if backend == DatabaseBackend::Postgres {
                for table in &self.tables {
                    txn.execute_sql(&format!(
                        "LOCK TABLE \"{}\" IN SHARE ROW EXCLUSIVE MODE",
                        table.table
                    ))
                    .await?;
                }
            }
            let mut collisions = Vec::new();
            let mut writes = Vec::with_capacity(self.tables.len());
            for table in &self.tables {
                let (groups, table_writes) = table.plan_for_fill(txn, backend).await?.finish();
                collisions.extend(table.collisions_for_fill(txn, backend, groups).await?);
                writes.push(table_writes);
            }
            aster_forge_db::pause_point!("name_key_columns.locked");
            refuse(collisions)?;
            let mut written = 0_u64;
            for (table, writes) in self.tables.iter().zip(&writes) {
                table.write(txn, backend, writes).await?;
                written = written.saturating_add(u64::try_from(writes.len()).unwrap_or(u64::MAX));
            }
            Ok::<_, NameKeyColumnsError>(written)
        })
        .await?;

        let tables = self.tables.len();
        if written_rows == 0 {
            aster_forge_logging::debug!(tables, "name keys already filled");
        } else {
            aster_forge_logging::info!(tables, written_rows, "name keys filled");
        }
        Ok(NameKeyFill { written_rows })
    }

    /// The names, then the catalog: every table, its id and name columns, and with
    /// [`StoredKeys::Read`] its key column.
    async fn prepare(
        &self,
        manager: &SchemaManager<'_>,
        stored_keys: StoredKeys,
    ) -> Result<(), NameKeyColumnsError> {
        self.check_names()?;
        for table in &self.tables {
            if !manager.has_table(table.table).await? {
                return Err(NameKeyColumnsError::TableMissing { table: table.table });
            }
            let columns = [table.id, table.name]
                .into_iter()
                .chain((stored_keys == StoredKeys::Read).then_some(table.key));
            for column in columns {
                if !manager.has_column(table.table, column).await? {
                    return Err(NameKeyColumnsError::ColumnMissing {
                        table: table.table,
                        column,
                    });
                }
            }
        }
        Ok(())
    }

    /// Refuses names that are not plain identifiers, no tables, a table named twice, and a table
    /// whose id, name and key columns are not three different columns (all compared without ASCII
    /// case, as `MySQL` and `SQLite` compare them).
    fn check_names(&self) -> Result<(), NameKeyColumnsError> {
        if self.tables.is_empty() {
            return Err(NameKeyColumnsError::NoTables);
        }
        for (index, table) in self.tables.iter().enumerate() {
            for name in [table.table, table.id, table.name, table.key] {
                if !is_plain_identifier(name) {
                    return Err(NameKeyColumnsError::InvalidName { name });
                }
            }
            if self
                .tables
                .get(..index)
                .unwrap_or_default()
                .iter()
                .any(|earlier| earlier.table.eq_ignore_ascii_case(table.table))
            {
                return Err(NameKeyColumnsError::DuplicateTable { table: table.table });
            }
            for (column, earlier) in [
                (table.name, table.id),
                (table.key, table.id),
                (table.key, table.name),
            ] {
                if column.eq_ignore_ascii_case(earlier) {
                    return Err(NameKeyColumnsError::DuplicateColumn {
                        table: table.table,
                        column,
                    });
                }
            }
        }
        Ok(())
    }
}

/// `Ok` without collisions, the refusal listing them otherwise.
fn refuse(collisions: Vec<NameKeyCollision>) -> Result<(), NameKeyColumnsError> {
    if collisions.is_empty() {
        Ok(())
    } else {
        Err(NameKeyColumnsError::Refused(NameKeyRefusal { collisions }))
    }
}
