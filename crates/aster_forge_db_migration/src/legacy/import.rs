//! Moving the rows of a legacy table into its `aster_forge_*` table.

use aster_forge_db::{DriverError, DriverStage};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{
    DatabaseBackend, DatabaseTransaction, DbErr, QueryResult, TransactionTrait,
};

use sql::{SourceRows, execute, quote};

mod check;
mod copy;
mod derive;
mod error;
mod limits;
mod parents;
mod sql;
#[cfg(test)]
mod tests;
pub use copy::insert_keeping_ids;
pub use error::LegacyImportError;
pub use limits::{ByteLimit, OversizedValue};
pub use parents::ParentKey;

/// How the rows of one legacy table map into its `aster_forge_*` table.
///
/// Products take one from the crate that owns the table (`aster_forge_audit::legacy::import()`),
/// optionally point it at another source table name with [`Self::from_table`], and call
/// [`Self::run`] (or [`Self::discard`]) from a product migration:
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
    /// Rows of other tables every legacy row needs first.
    parents: &'static [ParentKey],
    /// The most bytes the target stores in a copied column.
    limits: &'static [ByteLimit],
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
            parents: &[],
            limits: &[],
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

    /// The Forge table's foreign keys: legacy rows whose parent is missing are refused first.
    #[must_use]
    pub const fn parents(mut self, keys: &'static [ParentKey]) -> Self {
        self.parents = keys;
        self
    }

    /// The most bytes the Forge table stores in copied columns: longer legacy values are refused
    /// before anything changes ([`LegacyImportError::TooLong`]).
    #[must_use]
    pub const fn byte_limits(mut self, limits: &'static [ByteLimit]) -> Self {
        self.limits = limits;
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
    ///    included) with a different row already in the Forge table, and no legacy value is
    ///    longer than its [`ByteLimit`].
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
            return Ok(self.no_legacy_table());
        }
        if !manager.has_table(self.target).await? {
            return Err(LegacyImportError::TargetMissing {
                target: self.target,
            });
        }
        let db = manager.get_connection();
        let backend = manager.get_database_backend();
        self.check_limits_mapped(backend)?;
        let columns = self.mapped_columns(db, backend).await?;
        self.check_duplicate_keys(db, backend).await?;
        self.check_conflicts(db, backend, &columns).await?;
        self.check_parents(manager, db, backend).await?;
        self.check_byte_limits(db, backend, &columns).await?;

        let transaction = db.begin().await?;
        let total = self
            .count(
                &transaction,
                backend,
                &self.source_rows(backend, SourceRows::All),
            )
            .await?;
        let already_present = self
            .count(
                &transaction,
                backend,
                &self.source_rows(backend, SourceRows::InTarget),
            )
            .await?;
        let expected = total.saturating_sub(already_present);
        let computed = self.compute_values(&transaction, backend).await?;
        let inserted = self.copy_missing(&transaction, backend, &columns).await?;
        let transaction = self
            .verify_copy(transaction, backend, total, expected, inserted, computed)
            .await?;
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
        aster_forge_logging::info!(
            legacy_table = %self.legacy_table,
            table = self.target,
            inserted,
            already_present,
            "legacy table imported"
        );
        Ok(LegacyImportOutcome::Imported {
            inserted,
            already_present,
        })
    }

    /// After the copy: checks the inserted count, fills `computed`, and checks that all `total`
    /// rows are present; a failed check rolls the transaction back and returns its error.
    async fn verify_copy(
        &self,
        transaction: DatabaseTransaction,
        backend: DatabaseBackend,
        total: u64,
        expected: u64,
        inserted: u64,
        computed: Vec<derive::ComputedRow>,
    ) -> Result<DatabaseTransaction, LegacyImportError> {
        if inserted != expected {
            return rollback_preserving_error(
                transaction,
                LegacyImportError::CountMismatch {
                    legacy_table: self.legacy_table.clone(),
                    expected,
                    inserted,
                },
            )
            .await;
        }
        let unfilled = self.store_computed(&transaction, computed).await?;
        if unfilled != 0 {
            return rollback_preserving_error(
                transaction,
                LegacyImportError::Incomplete {
                    legacy_table: self.legacy_table.clone(),
                    target: self.target,
                    missing: unfilled,
                },
            )
            .await;
        }
        let missing = total.saturating_sub(
            self.count(
                &transaction,
                backend,
                &self.source_rows(backend, SourceRows::InTarget),
            )
            .await?,
        );
        if missing != 0 {
            return rollback_preserving_error(
                transaction,
                LegacyImportError::Incomplete {
                    legacy_table: self.legacy_table.clone(),
                    target: self.target,
                    missing,
                },
            )
            .await;
        }
        Ok(transaction)
    }

    /// There is no legacy table: already imported and dropped, or never there. Every start after
    /// the adoption release gets here, so it is DEBUG.
    fn no_legacy_table(&self) -> LegacyImportOutcome {
        aster_forge_logging::debug!(
            legacy_table = %self.legacy_table,
            table = self.target,
            "no legacy table"
        );
        LegacyImportOutcome::NoLegacyTable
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
            return Ok(self.no_legacy_table());
        }
        self.drop_source(manager).await?;
        aster_forge_logging::info!(
            legacy_table = %self.legacy_table,
            table = self.target,
            "legacy table discarded"
        );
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
}

/// Rolls `transaction` back and returns the import's own check error; a failed rollback is
/// logged at WARN and never replaces it (the crate's cleanup rule).
async fn rollback_preserving_error<T>(
    transaction: DatabaseTransaction,
    error: LegacyImportError,
) -> Result<T, LegacyImportError> {
    let rollback_error = transaction.rollback().await.err();
    Err(preserve_import_error(error, rollback_error))
}

/// Keeps the import's error when its rollback also failed, logging the rollback error.
fn preserve_import_error(
    error: LegacyImportError,
    rollback_error: Option<DbErr>,
) -> LegacyImportError {
    if let Some(rollback_error) = rollback_error {
        let rollback_error = DriverError::new(DriverStage::Rollback, rollback_error);
        aster_forge_logging::warn!(
            rollback_error = &rollback_error as &dyn std::error::Error,
            "failed to rollback legacy import transaction after an import verification failure"
        );
    }
    error
}

/// The prefix of every Forge table's name.
const FORGE_TABLE_PREFIX: &str = "aster_forge_";
