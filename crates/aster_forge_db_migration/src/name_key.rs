//! [`NameKeyColumns`] (feature `name-key`): a product migration that fills the 16-byte name key
//! column ([`aster_forge_validation::name_key`]) of existing rows, after a preflight that refuses
//! while rows share a key within their scope.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::bind_limit::items_per_statement;
use aster_forge_db::transaction::with_transaction;
use aster_forge_validation::name_key::{FoldedName, NameKey};
use sea_orm_migration::prelude::{
    Alias, Expr, ExprTrait as _, LockType, Order, Query, SchemaManager,
};
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend, QueryResult, Statement, Value};

mod error;
#[cfg(test)]
mod tests;

pub use error::{NameKeyCollision, NameKeyColumnsError, NamedRow};

/// The longest name accepted: `PostgreSQL`'s identifier limit in bytes (`MySQL`'s is 64).
const NAME_MAX_LEN: usize = 63;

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
/// // The upgrade's first migration, before any schema change:
/// live_names().check(manager).await?;
/// // After adding the nullable `name_key` columns (`ddl::name_key`), before making them
/// // NOT NULL and swapping the unique indexes:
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
/// [`Self::check`] reads every row, computes every key, and refuses with
/// [`NameKeyColumnsError::Refused`], listing every group of rows that share a key within a scope
/// (their ids, scope and stored names), when there is one. It changes nothing and needs no key
/// column, so a product runs it as a preflight before any schema change: nothing is renamed
/// automatically, the operator renames the listed rows with the old version and starts again.
///
/// [`Self::fill`] does the same in one transaction that holds writers off every table
/// (`LOCK TABLE ... IN SHARE ROW EXCLUSIVE MODE` on `PostgreSQL`, `SELECT ... FOR UPDATE` of
/// every row on `MySQL`, `BEGIN IMMEDIATE` on `SQLite`), and then writes the key of every row
/// whose stored key differs, in statements of as many rows as the backend's bind limit allows
/// (an update joined with a `VALUES` list of ids and keys, so the id column needs an index). A
/// refusal or a failed statement rolls everything back. Idempotent: a rerun finds every key in
/// place and writes nothing; it also repairs keys written by another folding.
///
/// Both read every row of every table into memory (the id, the name and the scope values). The
/// stored names may be different spellings of one name, so the unique index on the key can only
/// be built after `fill`; until then the product's instances must be stopped, since an old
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

/// One row as read.
#[derive(Clone, Debug, Eq, PartialEq)]
struct StoredRow {
    id: i64,
    name: Option<String>,
    scope: Vec<Option<i64>>,
    /// The stored key, when the key column was read.
    key: Option<Vec<u8>>,
}

/// The key one row gets.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct KeyWrite {
    id: i64,
    key: Option<NameKey>,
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

    /// Every row, ordered by id; with `key`, the stored key too; with `lock`, `FOR UPDATE`.
    async fn read_rows<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
        key: bool,
        lock: bool,
    ) -> Result<Vec<StoredRow>, NameKeyColumnsError> {
        let mut select = Query::select();
        select
            .expr(integer(backend, Expr::col(Alias::new(self.id))))
            .column(Alias::new(self.name));
        for expression in &self.scope {
            select.expr(integer(backend, expression.clone()));
        }
        if key {
            select.column(Alias::new(self.key));
        }
        select
            .from(Alias::new(self.table))
            .order_by(Alias::new(self.id), Order::Asc);
        if lock {
            select.lock(LockType::Update);
        }
        db.query_all_raw(backend.build(&select))
            .await?
            .iter()
            .map(|row| self.stored_row(row, key))
            .collect()
    }

    fn stored_row(&self, row: &QueryResult, key: bool) -> Result<StoredRow, NameKeyColumnsError> {
        let scope_end = 2 + self.scope.len();
        Ok(StoredRow {
            id: row.try_get_by_index::<i64>(0)?,
            name: row.try_get_by_index::<Option<String>>(1)?,
            scope: (2..scope_end)
                .map(|index| row.try_get_by_index::<Option<i64>>(index))
                .collect::<Result<_, _>>()?,
            key: if key {
                row.try_get_by_index::<Option<Vec<u8>>>(scope_end)?
            } else {
                None
            },
        })
    }

    /// Adds every group of `rows` sharing a key within a scope to `collisions`; with
    /// `writes_wanted`, returns the keys that differ from the stored ones (none otherwise). Pure,
    /// so the decision is tested without a database.
    fn plan(
        &self,
        rows: &[StoredRow],
        writes_wanted: bool,
        collisions: &mut Vec<NameKeyCollision>,
    ) -> Result<Vec<KeyWrite>, NameKeyColumnsError> {
        let mut ids = BTreeSet::new();
        let mut holders: BTreeMap<(Vec<i64>, NameKey), Vec<usize>> = BTreeMap::new();
        let mut writes = Vec::new();
        for (index, row) in rows.iter().enumerate() {
            if !ids.insert(row.id) {
                return Err(NameKeyColumnsError::IdNotUnique {
                    table: self.table,
                    id: row.id,
                });
            }
            let key = row.name.as_deref().map(|name| FoldedName::new(name).key());
            if let Some(key) = key
                && let Some(scope) = row.scope.iter().copied().collect::<Option<Vec<i64>>>()
            {
                holders.entry((scope, key)).or_default().push(index);
            }
            let stored = row.key.as_deref();
            if writes_wanted && stored != key.as_ref().map(|key| key.as_bytes().as_slice()) {
                writes.push(KeyWrite { id: row.id, key });
            }
        }
        let mut found: Vec<NameKeyCollision> = holders
            .into_iter()
            .filter(|(_, holders)| holders.len() > 1)
            .map(|((scope, _), holders)| NameKeyCollision {
                table: self.table,
                scope,
                rows: holders
                    .into_iter()
                    .filter_map(|index| rows.get(index))
                    .map(|row| NamedRow {
                        id: row.id,
                        name: row.name.clone().unwrap_or_default(),
                    })
                    .collect(),
            })
            .collect();
        found.sort_by_key(|collision| collision.rows.first().map(|row| row.id));
        collisions.extend(found);
        Ok(writes)
    }

    /// Writes `writes` in statements of as many rows as the backend's bind limit allows, each
    /// an update joined with a list of `(id, key)` rows, so a statement costs one lookup by id
    /// per row (a `CASE` over the ids would cost one comparison per listed id per row).
    async fn write<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
        writes: &[KeyWrite],
    ) -> Result<(), NameKeyColumnsError> {
        // Two values per row: the id and the key.
        let per_statement = items_per_statement(backend, NonZeroUsize::MIN.saturating_add(1));
        for chunk in writes.chunks(per_statement.get()) {
            let mut values = Vec::with_capacity(chunk.len() * 2);
            for write in chunk {
                values.push(Value::from(write.id));
                values.push(write.key.map_or(Value::Bytes(None), Value::from));
            }
            db.execute_raw(Statement::from_sql_and_values(
                backend,
                self.update_sql(backend, chunk.len()),
                values,
            ))
            .await?;
        }
        Ok(())
    }

    /// The update of [`Self::write`] for `rows` rows. The names are plain identifiers
    /// ([`is_plain_identifier`]), so quoting them is enough.
    fn update_sql(&self, backend: DatabaseBackend, rows: usize) -> String {
        let (table, id, key) = (self.table, self.id, self.key);
        match backend {
            DatabaseBackend::Postgres => {
                let list = (0..rows)
                    .map(|row| format!("(${}::bigint, ${}::bytea)", 2 * row + 1, 2 * row + 2))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "UPDATE \"{table}\" SET \"{key}\" = v.k FROM (VALUES {list}) AS v (id, k) \
                     WHERE \"{table}\".\"{id}\" = v.id"
                )
            }
            // Row constructors in a derived table: MySQL 8.0.19 and later.
            DatabaseBackend::MySql => {
                let list = vec!["ROW(?, ?)"; rows].join(", ");
                format!(
                    "UPDATE `{table}` JOIN (VALUES {list}) AS v ON `{table}`.`{id}` = v.column_0 \
                     SET `{table}`.`{key}` = v.column_1"
                )
            }
            // UPDATE ... FROM: SQLite 3.33 and later.
            _ => {
                let list = vec!["(?, ?)"; rows].join(", ");
                format!(
                    "UPDATE \"{table}\" SET \"{key}\" = v.column2 FROM (VALUES {list}) AS v \
                     WHERE \"{table}\".\"{id}\" = v.column1"
                )
            }
        }
    }
}

/// `expression` as a 64-bit integer on every backend, so any integer column or expression reads
/// back as `i64` (sqlx's `PostgreSQL` decoding is exact).
fn integer(backend: DatabaseBackend, expression: Expr) -> Expr {
    let target = match backend {
        DatabaseBackend::Postgres => "BIGINT",
        DatabaseBackend::MySql => "SIGNED",
        _ => "INTEGER",
    };
    expression.cast_as(Alias::new(target))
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

    /// The preflight: checks the names, that every table and its `id` and `name` columns exist,
    /// and that no two rows share a key within a scope, without changing anything or needing
    /// the key column. Rows are read without locks: [`Self::fill`] checks again under its locks.
    ///
    /// # Errors
    ///
    /// [`NameKeyColumnsError::InvalidName`], [`NameKeyColumnsError::NoTables`],
    /// [`NameKeyColumnsError::DuplicateTable`] and [`NameKeyColumnsError::DuplicateColumn`]
    /// before any database access; [`NameKeyColumnsError::TableMissing`] and
    /// [`NameKeyColumnsError::ColumnMissing`] from the catalog;
    /// [`NameKeyColumnsError::IdNotUnique`] and [`NameKeyColumnsError::Refused`] from the rows;
    /// [`NameKeyColumnsError::Database`] when a statement fails.
    pub async fn check(&self, manager: &SchemaManager<'_>) -> Result<(), NameKeyColumnsError> {
        self.prepare(manager, false).await?;
        let db = manager.get_connection();
        let backend = manager.get_database_backend();
        let mut collisions = Vec::new();
        for table in &self.tables {
            let rows = table.read_rows(db, backend, false, false).await?;
            table.plan(&rows, false, &mut collisions)?;
        }
        refuse(collisions)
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
        self.prepare(manager, true).await?;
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
                let rows = table
                    .read_rows(txn, backend, true, backend == DatabaseBackend::MySql)
                    .await?;
                writes.push(table.plan(&rows, true, &mut collisions)?);
            }
            refuse(collisions)?;
            let mut written = 0_u64;
            for (table, writes) in self.tables.iter().zip(&writes) {
                table.write(txn, backend, writes).await?;
                written += u64::try_from(writes.len()).unwrap_or(u64::MAX);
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

    /// The names, then the catalog: every table, its id and name columns, and with `key` its key
    /// column.
    async fn prepare(
        &self,
        manager: &SchemaManager<'_>,
        key: bool,
    ) -> Result<(), NameKeyColumnsError> {
        self.check_names()?;
        for table in &self.tables {
            if !manager.has_table(table.table).await? {
                return Err(NameKeyColumnsError::TableMissing { table: table.table });
            }
            let columns = [table.id, table.name]
                .into_iter()
                .chain(key.then_some(table.key));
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
        Err(NameKeyColumnsError::Refused { collisions })
    }
}

/// ASCII letters, digits and underscores, not starting with a digit, 1 to 63 bytes: a name every
/// backend accepts quoted or not, which nothing can break out of.
fn is_plain_identifier(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() <= NAME_MAX_LEN
        && bytes.first().is_some_and(|first| !first.is_ascii_digit())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}
