//! Moving the rows of a legacy table into its `aster_forge_*` table.

use std::collections::BTreeSet;

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{
    ConnectionTrait, DatabaseBackend, ExecResult, QueryResult, Statement, TransactionTrait, Value,
};

use super::name::ColumnName;

#[cfg(test)]
mod tests;

/// How the rows of one legacy table map into its `aster_forge_*` table.
///
/// Products take one from the crate that owns the table (`aster_forge_audit::legacy::import()`),
/// optionally point it
/// at another source table name with [`Self::from_table`], and call [`Self::run`] (or
/// [`Self::discard`]) from a product migration:
///
/// ```ignore
/// async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
///     aster_forge_audit::legacy::import().run(manager).await?;
///     Ok(())
/// }
/// ```
///
/// A domain crate describes the mapping of its table with [`Self::new`] and the builder methods;
/// columns the Forge table has and legacy rows lack are [`DerivedColumn`]s.
#[derive(Clone, Debug)]
pub struct LegacyImport {
    legacy_table: String,
    target: &'static str,
    /// Columns every legacy table of this kind has, copied into same-named target columns.
    columns: &'static [&'static str],
    /// Columns some legacy tables have (copied when present).
    optional_columns: &'static [&'static str],
    /// Primary key columns: a source row whose key is already in the target counts as imported.
    key: &'static [&'static str],
    /// Other unique keys of the target, checked for conflicts before anything changes.
    unique: &'static [&'static [&'static str]],
    /// An auto-increment key whose `PostgreSQL` sequence must move past the imported values.
    serial: Option<&'static str>,
    /// Target columns legacy rows lack, filled from each source row.
    derived: &'static [DerivedColumn],
}

/// A column of the Forge table that legacy rows don't have, and how the import fills it from each
/// legacy row. The legacy table is never altered: every value is computed during the copy.
#[derive(Clone, Copy, Debug)]
pub struct DerivedColumn {
    /// The Forge table's column.
    pub column: &'static str,
    /// How its value follows from the legacy row.
    pub value: DerivedValue,
}

/// How a [`DerivedColumn`] gets its value.
#[derive(Clone, Copy, Debug)]
pub enum DerivedValue {
    /// The value of the legacy column `from`, unchanged: a column the Forge table names
    /// differently (`user_id` becomes `account_id`). The legacy table must have `from`, which is
    /// copied only into this column. It may be part of a unique key: the conflict checks compare
    /// it before anything is written, and an already imported row must carry it.
    Column {
        /// The legacy column whose value the Forge column takes.
        from: &'static str,
    },
    /// `prefix` followed by the text of the legacy column `from` (for example `legacy:<id>`),
    /// computed by the database in the copy itself. It may be part of a unique key: the conflict
    /// checks compare it before anything is written, and an already imported row must carry it.
    /// `prefix` is a constant without quotes or backslashes.
    PrefixedText {
        /// The constant text before the value.
        prefix: &'static str,
        /// The legacy column whose value follows the prefix.
        from: &'static str,
    },
    /// Bytes computed by `compute` from the legacy row (its `from` columns, read by name), for
    /// values the database can't compute on every backend (`SQLite` has no SHA-256). Computed for
    /// every row the copy inserts before anything is written, and stored inside the copy
    /// transaction right after the insert, so no committed row lacks it. Never part of a key, and
    /// not compared for rows an interrupted run already imported (they got it in that run's
    /// transaction). Needs a primary key of one integer column.
    ComputedBytes {
        /// The legacy columns `compute` reads.
        from: &'static [&'static str],
        /// The value for one legacy row; an error refuses the import before any write.
        compute: fn(&QueryResult) -> Result<Vec<u8>, DbErr>,
    },
}

/// What [`LegacyImport::run`] or [`LegacyImport::discard`] did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LegacyImportOutcome {
    /// There is no legacy table (already imported and dropped, or the product never had it).
    NoLegacyTable,
    /// Rows were copied and the legacy table dropped. `already_present` rows were in the target
    /// from an earlier, interrupted run.
    Imported {
        /// Rows inserted now.
        inserted: u64,
        /// Rows found already imported.
        already_present: u64,
    },
    /// The legacy table was dropped without importing (short-lived state).
    Discarded,
}

/// Why [`LegacyImport::run`] refused or failed. Except for [`Self::Database`], nothing was
/// changed: the checks run before the copy, and the copy rolls back unless it verifies.
#[derive(Debug, thiserror::Error)]
pub enum LegacyImportError {
    /// The legacy table is a Forge table: its name starts with `aster_forge_` (compared without
    /// ASCII case, on every backend). Every Forge table has that prefix and no product legacy
    /// table does, so this is a `from_table` naming a Forge table, this import's target or
    /// another. Refused by [`LegacyImport::run`] and [`LegacyImport::discard`] before anything
    /// changes, since dropping the source after the import would drop a Forge table.
    #[error("legacy table {table} is a Forge table (it starts with aster_forge_)")]
    ForgeTable {
        /// The legacy table named.
        table: String,
    },
    /// The Forge table does not exist: the Forge migrations did not run first.
    #[error(
        "Forge table {target} does not exist; run the migrations through run_product_migrations"
    )]
    TargetMissing {
        /// The missing `aster_forge_*` table.
        target: &'static str,
    },
    /// The legacy table does not have the shape this import maps.
    #[error(
        "legacy table {legacy_table} does not have the expected shape (missing columns: {missing:?}; \
         columns no Forge column takes: {unexpected:?})"
    )]
    ShapeMismatch {
        /// The legacy table.
        legacy_table: String,
        /// Expected columns it lacks.
        missing: Vec<String>,
        /// Columns it has that the import would drop.
        unexpected: Vec<String>,
    },
    /// Legacy rows share a unique key once compared byte for byte (the Forge key columns are
    /// byte-exact; a legacy table without its unique index, or with a collation that is not, can
    /// hold them). Every duplicated key is listed; nothing changed.
    #[error("{legacy_table} holds duplicate {key:?} values compared byte for byte: {values:?}")]
    DuplicateKeys {
        /// The legacy table.
        legacy_table: String,
        /// The unique key's columns.
        key: Vec<String>,
        /// Every duplicated key value, column by column, as text.
        values: Vec<Vec<String>>,
    },
    /// Legacy rows collide on a unique key with different rows already in the Forge table.
    #[error("{rows} rows of {legacy_table} collide with existing rows of {target} on {key:?}")]
    Conflicts {
        /// The legacy table.
        legacy_table: String,
        /// The Forge table.
        target: &'static str,
        /// The colliding unique key.
        key: Vec<String>,
        /// How many legacy rows collide.
        rows: u64,
    },
    /// The copy did not insert exactly the missing rows; it was rolled back.
    #[error("copying {legacy_table} inserted {inserted} rows instead of {expected}; rolled back")]
    CountMismatch {
        /// The legacy table.
        legacy_table: String,
        /// Rows that should have been inserted.
        expected: u64,
        /// Rows actually inserted.
        inserted: u64,
    },
    /// After the copy, legacy rows were still missing from the Forge table; rolled back.
    #[error(
        "{missing} rows of {legacy_table} are missing from {target} after the copy; rolled back"
    )]
    Incomplete {
        /// The legacy table.
        legacy_table: String,
        /// The Forge table.
        target: &'static str,
        /// Rows not found in the target.
        missing: u64,
    },
    /// A statement failed.
    #[error(transparent)]
    Database(#[from] DbErr),
}

impl From<LegacyImportError> for DbErr {
    fn from(error: LegacyImportError) -> Self {
        match error {
            LegacyImportError::Database(error) => error,
            other => Self::Migration(other.to_string()),
        }
    }
}

impl LegacyImport {
    /// The rows of `legacy_table` into the Forge table `target`: every column of `columns` is
    /// copied into the same-named target column, and `key` (the target's primary key) decides
    /// which rows are already imported. Without further settings the legacy table must have
    /// exactly `columns`, the target has no other unique key, and no sequence moves.
    #[must_use]
    pub fn new(
        legacy_table: &'static str,
        target: &'static str,
        columns: &'static [&'static str],
        key: &'static [&'static str],
    ) -> Self {
        Self {
            legacy_table: legacy_table.to_owned(),
            target,
            columns,
            optional_columns: &[],
            key,
            unique: &[],
            serial: None,
            derived: &[],
        }
    }

    /// Columns some legacy tables have: copied when present, never required.
    #[must_use]
    pub const fn optional_columns(mut self, columns: &'static [&'static str]) -> Self {
        self.optional_columns = columns;
        self
    }

    /// The target's unique keys other than the primary key: legacy rows colliding on one with a
    /// different target row are refused before anything changes.
    #[must_use]
    pub const fn unique_keys(mut self, keys: &'static [&'static [&'static str]]) -> Self {
        self.unique = keys;
        self
    }

    /// The target's auto-increment key: on `PostgreSQL` its sequence moves past the imported
    /// values.
    #[must_use]
    pub const fn serial(mut self, column: &'static str) -> Self {
        self.serial = Some(column);
        self
    }

    /// Target columns legacy rows lack, each filled from the legacy row as [`DerivedValue`]
    /// says. The legacy table must not have them.
    #[must_use]
    pub const fn derived_columns(mut self, columns: &'static [DerivedColumn]) -> Self {
        self.derived = columns;
        self
    }

    /// Reads the legacy rows from `table` instead of the default legacy name.
    #[must_use]
    pub fn from_table(mut self, table: impl Into<String>) -> Self {
        self.legacy_table = table.into();
        self
    }

    /// The legacy table read.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.legacy_table
    }

    /// The `aster_forge_*` table written.
    #[must_use]
    pub const fn target(&self) -> &'static str {
        self.target
    }

    /// Copies the legacy rows into the Forge table, then drops the legacy table.
    ///
    /// 1. Checks before changing anything: the Forge table exists, the legacy table has exactly
    ///    the mapped columns (and the legacy columns [`DerivedValue::Column`] reads), no two legacy
    ///    rows share a unique key compared byte for byte, and no legacy row collides on a unique
    ///    key (derived [`DerivedValue::Column`] and [`DerivedValue::PrefixedText`] columns
    ///    included) with a different row already in the Forge table.
    /// 2. In one transaction, server-side (`INSERT ... SELECT`, no row passes through the
    ///    application): computes the [`DerivedValue::ComputedBytes`] values of the rows to insert
    ///    (reading them is the only thing that passes through the application, and a failure
    ///    refuses before any write), inserts every legacy row whose primary key is not in the Forge
    ///    table yet, stores those values, checks that exactly those rows were inserted and that
    ///    every legacy row is now present, and rolls back otherwise. On `PostgreSQL` the key
    ///    sequence moves past the copied ids.
    /// 3. Drops the legacy table last (on `MySQL` that is non-transactional DDL, so it happens
    ///    only after everything verified).
    ///
    /// Idempotent: a rerun after it finished finds no legacy table; a rerun after an
    /// interruption between the copy and the drop finds every row already present and only
    /// drops the table.
    ///
    /// # Errors
    ///
    /// The [`LegacyImportError`] checks; [`LegacyImportError::Database`] for a failed statement.
    #[expect(
        clippy::disallowed_methods,
        reason = "a migration reports DbErr; the import verifies its rows inside the transaction, \
                  and an unknown commit outcome is safe: a rerun finds the copied rows present"
    )]
    pub async fn run(
        &self,
        manager: &SchemaManager<'_>,
    ) -> Result<LegacyImportOutcome, LegacyImportError> {
        self.refuse_forge_table()?;
        if !manager.has_table(&self.legacy_table).await? {
            return Ok(LegacyImportOutcome::NoLegacyTable);
        }
        if !manager.has_table(self.target).await? {
            return Err(LegacyImportError::TargetMissing {
                target: self.target,
            });
        }
        let db = manager.get_connection();
        let backend = manager.get_database_backend();
        let columns = self.mapped_columns(db, backend).await?;
        self.check_duplicate_keys(db, backend).await?;
        self.check_conflicts(db, backend, &columns).await?;

        let transaction = db.begin().await?;
        let total = self
            .count(&transaction, backend, &self.source_rows(backend, false))
            .await?;
        let already_present = self
            .count(&transaction, backend, &self.source_rows(backend, true))
            .await?;
        let expected = total - already_present;
        let computed = self.compute_values(&transaction, backend).await?;
        let inserted = self.copy_missing(&transaction, backend, &columns).await?;
        if inserted != expected {
            transaction.rollback().await?;
            return Err(LegacyImportError::CountMismatch {
                legacy_table: self.legacy_table.clone(),
                expected,
                inserted,
            });
        }
        let unfilled = self.store_computed(&transaction, computed).await?;
        if unfilled != 0 {
            transaction.rollback().await?;
            return Err(LegacyImportError::Incomplete {
                legacy_table: self.legacy_table.clone(),
                target: self.target,
                missing: unfilled,
            });
        }
        let missing = total
            - self
                .count(&transaction, backend, &self.source_rows(backend, true))
                .await?;
        if missing != 0 {
            transaction.rollback().await?;
            return Err(LegacyImportError::Incomplete {
                legacy_table: self.legacy_table.clone(),
                target: self.target,
                missing,
            });
        }
        if let (DatabaseBackend::Postgres, Some(serial)) = (backend, self.serial) {
            execute(
                &transaction,
                backend,
                &format!(
                    "SELECT setval(pg_get_serial_sequence('{target}', '{serial}'), \
                     GREATEST(COALESCE((SELECT MAX({column}) FROM {quoted}), 0), 0) + 1, false)",
                    target = self.target,
                    column = quote(backend, serial),
                    quoted = quote(backend, self.target),
                ),
            )
            .await?;
        }
        transaction.commit().await?;
        self.drop_source(manager).await?;
        Ok(LegacyImportOutcome::Imported {
            inserted,
            already_present,
        })
    }

    /// Drops the legacy table without importing it: for short-lived state (leases, login flows,
    /// pending tokens) that the adoption release may lose. Idempotent.
    ///
    /// # Errors
    ///
    /// [`LegacyImportError::Database`] when the catalog query or the drop fails.
    pub async fn discard(
        &self,
        manager: &SchemaManager<'_>,
    ) -> Result<LegacyImportOutcome, LegacyImportError> {
        self.refuse_forge_table()?;
        if !manager.has_table(&self.legacy_table).await? {
            return Ok(LegacyImportOutcome::NoLegacyTable);
        }
        self.drop_source(manager).await?;
        Ok(LegacyImportOutcome::Discarded)
    }

    /// Refuses a legacy table named as a Forge table ([`LegacyImportError::ForgeTable`]). The
    /// prefix is compared without ASCII case on every backend: some servers resolve a case
    /// variant to the Forge table, and no product legacy table starts with it in any case.
    fn refuse_forge_table(&self) -> Result<(), LegacyImportError> {
        let prefix = FORGE_TABLE_PREFIX.as_bytes();
        if self
            .legacy_table
            .as_bytes()
            .get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
        {
            return Err(LegacyImportError::ForgeTable {
                table: self.legacy_table.clone(),
            });
        }
        Ok(())
    }

    async fn drop_source(&self, manager: &SchemaManager<'_>) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new(self.legacy_table.as_str()))
                    .if_exists()
                    .to_owned(),
            )
            .await
    }

    /// The columns to copy: every expected column plus the optional ones present. Refuses a
    /// source that lacks an expected column or has one the copy would drop.
    async fn mapped_columns<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
    ) -> Result<Vec<&'static str>, LegacyImportError> {
        // The legacy table's names and the configured ones are compared as `ColumnName`s;
        // `missing` keeps the configured spelling, `unexpected` the legacy table's.
        let present_columns = table_columns(db, backend, &self.legacy_table).await?;
        let present: BTreeSet<ColumnName<'_>> = present_columns
            .iter()
            .map(|column| ColumnName::compared(backend, column))
            .collect();
        let known: BTreeSet<ColumnName<'_>> = self
            .columns
            .iter()
            .chain(self.optional_columns)
            .copied()
            .chain(self.derived_sources())
            .map(|column| ColumnName::compared(backend, column))
            .collect();
        let missing: Vec<String> = self
            .columns
            .iter()
            .copied()
            .chain(self.derived_sources())
            .filter(|column| !present.contains(&ColumnName::compared(backend, column)))
            .map(str::to_owned)
            .collect();
        let unexpected: Vec<String> = present
            .difference(&known)
            .map(|column| column.as_str().to_owned())
            .collect();
        if !missing.is_empty() || !unexpected.is_empty() {
            return Err(LegacyImportError::ShapeMismatch {
                legacy_table: self.legacy_table.clone(),
                missing,
                unexpected,
            });
        }
        Ok(self
            .columns
            .iter()
            .chain(
                self.optional_columns
                    .iter()
                    .filter(|column| present.contains(&ColumnName::compared(backend, column))),
            )
            .copied()
            .collect())
    }

    /// Refuses legacy rows that share a unique key compared byte for byte, listing every such key:
    /// the byte-exact Forge key would refuse them halfway through the copy. A derived
    /// [`DerivedValue::Column`] or [`DerivedValue::PrefixedText`] key column is compared as
    /// derived. Rows with a `NULL` in the key never collide.
    async fn check_duplicate_keys<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
    ) -> Result<(), LegacyImportError> {
        for unique in self.unique {
            // A derived key column is read from its legacy source column.
            let exact = |column: &str| {
                let value = self.source_value(backend, column);
                match backend {
                    DatabaseBackend::MySql => format!("CAST(({value}) AS BINARY)"),
                    // A legacy column may declare `NOCASE`; `GROUP BY` would follow it.
                    DatabaseBackend::Sqlite => format!("({value}) COLLATE BINARY"),
                    _ => format!("({value})"),
                }
            };
            let as_text = |column: &str| {
                let value = self.source_value(backend, column);
                match backend {
                    DatabaseBackend::MySql => {
                        format!(
                            "CAST(MIN(CAST(({value}) AS BINARY)) AS CHAR CHARACTER SET utf8mb4)"
                        )
                    }
                    _ => format!("CAST(MIN({value}) AS TEXT)"),
                }
            };
            let grouped = unique
                .iter()
                .map(|column| exact(column))
                .collect::<Vec<_>>();
            let not_null = unique
                .iter()
                .map(|column| format!("({}) IS NOT NULL", self.source_value(backend, column)))
                .collect::<Vec<_>>()
                .join(" AND ");
            let sql = format!(
                "SELECT {select} FROM {source} s WHERE {not_null} GROUP BY {group} \
                 HAVING COUNT(*) > 1 ORDER BY {group}",
                select = unique
                    .iter()
                    .map(|column| as_text(column))
                    .collect::<Vec<_>>()
                    .join(", "),
                source = quote(backend, &self.legacy_table),
                group = grouped.join(", "),
            );
            let values = db
                .query_all_raw(crate::forge::statement(backend, &sql, Vec::new()))
                .await?
                .iter()
                .map(|row| {
                    (0..unique.len())
                        .map(|index| row.try_get_by_index::<String>(index))
                        .collect::<Result<Vec<_>, _>>()
                })
                .collect::<Result<Vec<_>, _>>()?;
            if !values.is_empty() {
                return Err(LegacyImportError::DuplicateKeys {
                    legacy_table: self.legacy_table.clone(),
                    key: unique.iter().map(|column| (*column).to_owned()).collect(),
                    values,
                });
            }
        }
        Ok(())
    }

    /// Refuses legacy rows that would collide with different target rows: on a unique key with
    /// another primary key, or on the primary key with other content (an already imported row
    /// must be identical, so a rerun stays idempotent).
    async fn check_conflicts<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
        columns: &[&'static str],
    ) -> Result<(), LegacyImportError> {
        let same_content = columns
            .iter()
            .map(|column| equal(backend, column, true))
            .chain(
                self.derived
                    .iter()
                    .filter_map(|derived| self.derived_match(backend, derived.column, true)),
            )
            .collect::<Vec<_>>()
            .join(" AND ");
        let mut checks: Vec<(Vec<String>, String)> = self
            .unique
            .iter()
            .map(|unique| {
                let same_unique = unique
                    .iter()
                    .map(|column| {
                        self.derived_match(backend, column, false)
                            .unwrap_or_else(|| equal(backend, column, false))
                    })
                    .collect::<Vec<_>>()
                    .join(" AND ");
                (
                    unique.iter().map(|column| (*column).to_owned()).collect(),
                    format!("{same_unique} AND NOT ({})", self.key_match(backend)),
                )
            })
            .collect();
        checks.push((
            self.key.iter().map(|column| (*column).to_owned()).collect(),
            format!("{} AND NOT ({same_content})", self.key_match(backend)),
        ));
        for (key, collides) in checks {
            let rows = self
                .count(
                    db,
                    backend,
                    &format!(
                        "FROM {source} s WHERE EXISTS (SELECT 1 FROM {target} t WHERE {collides})",
                        source = quote(backend, &self.legacy_table),
                        target = quote(backend, self.target),
                    ),
                )
                .await?;
            if rows > 0 {
                return Err(LegacyImportError::Conflicts {
                    legacy_table: self.legacy_table.clone(),
                    target: self.target,
                    key,
                    rows,
                });
            }
        }
        Ok(())
    }

    /// Inserts every source row whose primary key is not in the target, server-side, with the
    /// derived columns (computed ones as placeholders). Returns the rows inserted.
    async fn copy_missing<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
        columns: &[&'static str],
    ) -> Result<u64, DbErr> {
        let mut target_columns: Vec<String> = columns
            .iter()
            .map(|column| quote(backend, column))
            .collect();
        let mut source_values: Vec<String> = columns
            .iter()
            .map(|column| format!("s.{}", quote(backend, column)))
            .collect();
        for derived in self.derived {
            target_columns.push(quote(backend, derived.column));
            source_values.push(derived_value(backend, derived.value));
        }
        let hint = if backend == DatabaseBackend::MySql {
            keep_zero_ids_hint(db).await?
        } else {
            String::new()
        };
        Ok(execute(
            db,
            backend,
            &format!(
                "INSERT {hint}INTO {target} ({column_list}) SELECT {source_values} FROM {source} s \
                 WHERE NOT EXISTS (SELECT 1 FROM {target} t WHERE {key_match})",
                target = quote(backend, self.target),
                column_list = target_columns.join(", "),
                source_values = source_values.join(", "),
                source = quote(backend, &self.legacy_table),
                key_match = self.key_match(backend),
            ),
        )
        .await?
        .rows_affected())
    }

    /// The legacy columns [`DerivedValue::Column`]s read and no plain column copies.
    fn derived_sources(&self) -> impl Iterator<Item = &'static str> {
        self.derived
            .iter()
            .filter_map(|derived| match derived.value {
                DerivedValue::Column { from } => Some(from),
                DerivedValue::PrefixedText { .. } | DerivedValue::ComputedBytes { .. } => None,
            })
    }

    /// How the target column `column` is derived in SQL, when it is a [`DerivedValue::Column`] or
    /// [`DerivedValue::PrefixedText`] column (`None` for a plain or computed column). The names
    /// are compared as `ColumnName`s, as the backend compares column names.
    fn derived_in_sql(&self, backend: DatabaseBackend, column: &str) -> Option<DerivedValue> {
        let column = ColumnName::compared(backend, column);
        let derived = self
            .derived
            .iter()
            .find(|derived| ColumnName::compared(backend, derived.column) == column)?;
        match derived.value {
            DerivedValue::Column { .. } | DerivedValue::PrefixedText { .. } => Some(derived.value),
            DerivedValue::ComputedBytes { .. } => None,
        }
    }

    /// The value of a key `column` (primary or unique) for the source row `s`: derived from it
    /// for a [`DerivedValue::Column`] or [`DerivedValue::PrefixedText`] column, which the legacy
    /// table lacks, read from it otherwise.
    fn source_value(&self, backend: DatabaseBackend, column: &str) -> String {
        self.derived_in_sql(backend, column).map_or_else(
            || format!("s.{}", quote(backend, column)),
            |value| derived_value(backend, value),
        )
    }

    /// `t.<column>` equals its value derived from `s`, when `column` is a [`DerivedValue::Column`]
    /// or [`DerivedValue::PrefixedText`] column (`None` otherwise: a plain or computed column).
    fn derived_match(
        &self,
        backend: DatabaseBackend,
        column: &str,
        null_safe: bool,
    ) -> Option<String> {
        let value = self.derived_in_sql(backend, column)?;
        Some(equal_to(
            backend,
            &format!("t.{}", quote(backend, column)),
            &derived_value(backend, value),
            null_safe,
        ))
    }

    /// The [`DerivedValue::ComputedBytes`] values of every legacy row not yet in the target, by
    /// primary key, computed before anything is written.
    async fn compute_values<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
    ) -> Result<Vec<ComputedRow>, DbErr> {
        let computed: Vec<(&'static str, &'static [&'static str], ComputeBytes)> = self
            .derived
            .iter()
            .filter_map(|derived| match derived.value {
                DerivedValue::ComputedBytes { from, compute } => {
                    Some((derived.column, from, compute))
                }
                DerivedValue::Column { .. } | DerivedValue::PrefixedText { .. } => None,
            })
            .collect();
        if computed.is_empty() {
            return Ok(Vec::new());
        }
        let [key] = self.key else {
            return Err(DbErr::Custom(format!(
                "importing {}: computed columns need a primary key of one integer column",
                self.target
            )));
        };
        // Not a name comparison: each computation reads its columns by the label it names, so
        // every spelling is selected (only exact repeats are merged), even where the backend
        // resolves two spellings to one column.
        let read: BTreeSet<&str> = computed
            .iter()
            .flat_map(|(_, from, _)| from.iter().copied())
            .collect();
        // The key is read as the target names it, from its legacy column when it is derived.
        let key_value = self.source_value(backend, key);
        let select = read
            .iter()
            .map(|column| format!("s.{}", quote(backend, column)))
            .chain([format!("{key_value} AS {}", quote(backend, key))])
            .collect::<Vec<_>>()
            .join(", ");
        let from = match backend {
            DatabaseBackend::Postgres => "$1",
            _ => "?",
        };
        let sql = format!(
            "SELECT {select} FROM {source} s \
             WHERE {key_value} >= {from} \
             AND NOT EXISTS (SELECT 1 FROM {target} t WHERE {key_match}) \
             ORDER BY {key_value} LIMIT {COMPUTE_BATCH_ROWS}",
            source = quote(backend, &self.legacy_table),
            target = quote(backend, self.target),
            key_match = self.key_match(backend),
        );
        // In key order, a batch at a time: only the computed values stay in memory, never the
        // legacy rows (mail payloads can be large).
        // The first batch starts at `i64::MIN` inclusive (a row keyed `i64::MIN` is read too); each
        // later one just after the last key read.
        let mut computed_rows = Vec::new();
        let mut from = i64::MIN;
        loop {
            let rows = db
                .query_all_raw(crate::forge::statement(backend, &sql, vec![from.into()]))
                .await?;
            let mut last = None;
            for row in &rows {
                let id: i64 = row.try_get("", key)?;
                let values = computed
                    .iter()
                    .map(|(column, _, compute)| Ok((*column, compute(row)?)))
                    .collect::<Result<Vec<_>, DbErr>>()?;
                computed_rows.push(ComputedRow { id, values });
                last = Some(id);
            }
            match last.and_then(|last| last.checked_add(1)) {
                Some(next) if rows.len() == COMPUTE_BATCH_ROWS => from = next,
                _ => return Ok(computed_rows),
            }
        }
    }

    /// Stores the values [`Self::compute_values`] computed into the rows just inserted. Returns
    /// how many rows didn't take them (`0` on success).
    async fn store_computed<C: ConnectionTrait>(
        &self,
        db: &C,
        computed: Vec<ComputedRow>,
    ) -> Result<u64, DbErr> {
        let [key] = self.key else {
            return Ok(0);
        };
        let mut unfilled = 0;
        for ComputedRow { id, values } in computed {
            let mut update = Query::update();
            update.table(Alias::new(self.target));
            for (column, bytes) in values {
                update.value(Alias::new(column), bytes);
            }
            update.and_where(Expr::col(Alias::new(*key)).eq(id));
            if db.execute(&update).await?.rows_affected() != 1 {
                unfilled += 1;
            }
        }
        Ok(unfilled)
    }

    /// `t.<key>` equals its source value for every primary key column: `s.<key>`, or the value
    /// derived from `s` for a derived key column (a [`DerivedValue::Column`] key compares with
    /// the legacy column it is copied from).
    fn key_match(&self, backend: DatabaseBackend) -> String {
        self.key
            .iter()
            .map(|column| {
                self.derived_match(backend, column, false)
                    .unwrap_or_else(|| equal(backend, column, false))
            })
            .collect::<Vec<_>>()
            .join(" AND ")
    }

    /// `FROM <source> s`, optionally only the rows already in the target.
    fn source_rows(&self, backend: DatabaseBackend, present_in_target: bool) -> String {
        let rows = format!("FROM {} s", quote(backend, &self.legacy_table));
        if present_in_target {
            format!(
                "{rows} WHERE EXISTS (SELECT 1 FROM {} t WHERE {})",
                quote(backend, self.target),
                self.key_match(backend)
            )
        } else {
            rows
        }
    }

    async fn count<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
        from: &str,
    ) -> Result<u64, DbErr> {
        let row = db
            .query_one_raw(crate::forge::statement(
                backend,
                &format!("SELECT COUNT(*) {from}"),
                Vec::new(),
            ))
            .await?
            .ok_or_else(|| DbErr::RecordNotFound("COUNT(*) returned no row".to_owned()))?;
        let count: i64 = row.try_get_by_index(0)?;
        <u64 as TryFrom<i64>>::try_from(count)
            .map_err(|_| DbErr::Custom(format!("negative row count {count}")))
    }
}

/// The prefix of every Forge table's name.
const FORGE_TABLE_PREFIX: &str = "aster_forge_";

/// Legacy rows read per statement while computing [`DerivedValue::ComputedBytes`] values.
const COMPUTE_BATCH_ROWS: usize = 500;

/// A [`DerivedValue::ComputedBytes`] function.
type ComputeBytes = fn(&QueryResult) -> Result<Vec<u8>, DbErr>;

/// The [`DerivedValue::ComputedBytes`] values of one row to insert.
struct ComputedRow {
    /// The row's primary key.
    id: i64,
    /// Each computed column and its value.
    values: Vec<(&'static str, Vec<u8>)>,
}

/// The SQL value of a derived column over the source row `s`. A computed column gets empty bytes
/// in the insert, replaced inside the same transaction.
fn derived_value(backend: DatabaseBackend, value: DerivedValue) -> String {
    match (value, backend) {
        (DerivedValue::Column { from }, _) => format!("s.{}", quote(backend, from)),
        (DerivedValue::PrefixedText { prefix, from }, DatabaseBackend::MySql) => {
            format!("CONCAT('{prefix}', s.{})", quote(backend, from))
        }
        (DerivedValue::PrefixedText { prefix, from }, _) => {
            format!("'{prefix}' || CAST(s.{} AS TEXT)", quote(backend, from))
        }
        (DerivedValue::ComputedBytes { .. }, DatabaseBackend::Postgres) => "''::bytea".to_owned(),
        (DerivedValue::ComputedBytes { .. }, _) => "X''".to_owned(),
    }
}

/// A `MySQL` optimizer hint that keeps stored `AUTO_INCREMENT` ids of `0` for one statement:
/// the session's `sql_mode` plus `NO_AUTO_VALUE_ON_ZERO` (otherwise `MySQL` renumbers them).
/// Statement-scoped, so the pooled connection's session is left as it was on every path.
async fn keep_zero_ids_hint<C: ConnectionTrait>(db: &C) -> Result<String, DbErr> {
    let mode: String = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::MySql,
            "SELECT @@SESSION.sql_mode",
        ))
        .await?
        .map(|row| row.try_get_by_index::<String>(0))
        .transpose()?
        .unwrap_or_default();
    // Mode names are upper-case words; anything else would not be a valid hint literal.
    if !mode
        .bytes()
        .all(|byte| byte.is_ascii_uppercase() || byte == b'_' || byte == b',')
    {
        return Err(DbErr::Custom(format!("unexpected MySQL sql_mode {mode:?}")));
    }
    let mode = if mode.is_empty() {
        "NO_AUTO_VALUE_ON_ZERO".to_owned()
    } else {
        format!("{mode},NO_AUTO_VALUE_ON_ZERO")
    };
    Ok(format!("/*+ SET_VAR(sql_mode = '{mode}') */ "))
}

async fn execute<C: ConnectionTrait>(
    db: &C,
    backend: DatabaseBackend,
    sql: &str,
) -> Result<ExecResult, DbErr> {
    db.execute_raw(crate::forge::statement(backend, sql, Vec::new()))
        .await
}

/// The column names of `table` in the connection's current schema or database.
async fn table_columns<C: ConnectionTrait>(
    db: &C,
    backend: DatabaseBackend,
    table: &str,
) -> Result<Vec<String>, DbErr> {
    let sql = match backend {
        DatabaseBackend::Postgres => {
            "SELECT column_name::text FROM information_schema.columns \
             WHERE table_schema = current_schema() AND table_name = $1"
        }
        DatabaseBackend::MySql => {
            "SELECT column_name FROM information_schema.columns \
             WHERE table_schema = DATABASE() AND table_name = ?"
        }
        _ => "SELECT name FROM pragma_table_info(?)",
    };
    let values: Vec<Value> = vec![table.into()];
    db.query_all_raw(crate::forge::statement(backend, sql, values))
        .await?
        .iter()
        .map(|row| row.try_get_by_index::<String>(0))
        .collect()
}

/// `t.<column>` equals `s.<column>`, optionally treating two `NULL`s as equal.
fn equal(backend: DatabaseBackend, column: &str, null_safe: bool) -> String {
    let column = quote(backend, column);
    equal_to(
        backend,
        &format!("t.{column}"),
        &format!("s.{column}"),
        null_safe,
    )
}

/// `left` equals `right`, optionally treating two `NULL`s as equal. On `MySQL` both sides are
/// compared as bytes: the Forge key columns are binary-collated while legacy tables use the server
/// default, and comparing two columns of different collations is an error there.
fn equal_to(backend: DatabaseBackend, left: &str, right: &str, null_safe: bool) -> String {
    match (backend, null_safe) {
        (DatabaseBackend::MySql, true) => {
            format!("CAST({left} AS BINARY) <=> CAST({right} AS BINARY)")
        }
        (DatabaseBackend::MySql, false) => {
            format!("CAST({left} AS BINARY) = CAST({right} AS BINARY)")
        }
        (DatabaseBackend::Postgres, true) => format!("{left} IS NOT DISTINCT FROM {right}"),
        (_, true) => format!("{left} IS {right}"),
        (_, false) => format!("{left} = {right}"),
    }
}

fn quote(backend: DatabaseBackend, identifier: &str) -> String {
    match backend {
        DatabaseBackend::MySql => format!("`{}`", identifier.replace('`', "``")),
        _ => format!("\"{}\"", identifier.replace('"', "\"\"")),
    }
}
