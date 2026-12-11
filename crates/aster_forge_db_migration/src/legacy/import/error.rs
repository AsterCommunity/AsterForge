//! Why a [`super::LegacyImport`] refused or failed.

use aster_forge_db::{DriverError, DriverStage};
use sea_orm_migration::prelude::DbErr;

/// Why [`super::LegacyImport::run`] refused or failed. Except for [`Self::Database`], nothing was
/// changed: the checks run before the copy, and the copy rolls back unless it verifies.
#[derive(Debug, thiserror::Error)]
pub enum LegacyImportError {
    /// The legacy table is a Forge table: its name starts with `aster_forge_` (compared without
    /// ASCII case, on every backend). Every Forge table has that prefix and no product legacy
    /// table does, so this is a `from_table` naming a Forge table, this import's target or
    /// another. Refused by [`super::LegacyImport::run`] and [`super::LegacyImport::discard`] before anything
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
    /// Legacy rows name parents (`column`, a [`super::ParentKey`]) that `parent_table` does not
    /// have yet: the table they belong to is imported later, or the rows are orphans. Every missing
    /// parent id is listed; nothing changed.
    #[error(
        "{count} {parent_table} ids named by {legacy_table} (as {column}) are missing; import \
         {parent_table} first",
        count = .ids.len()
    )]
    MissingParents {
        /// The legacy table.
        legacy_table: String,
        /// The Forge column naming the parent.
        column: &'static str,
        /// The parent table.
        parent_table: &'static str,
        /// Every missing parent id, ascending.
        ids: Vec<i64>,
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
    /// Legacy values are longer than the Forge table stores in `column` ([`super::ByteLimit`]).
    /// Every such value is listed by its row's `named_by` value; nothing changed. The operator
    /// shortens them in the legacy table and runs the migration again: the import never cuts a
    /// value.
    #[error(
        "{legacy_table}.{column} holds values longer than the {max_bytes} bytes {target} stores \
         ({list}); shorten them in {legacy_table} and run the migration again",
        list = oversized(named_by, values)
    )]
    TooLong {
        /// The legacy table.
        legacy_table: String,
        /// The Forge table.
        target: &'static str,
        /// The copied column.
        column: &'static str,
        /// The column naming each row.
        named_by: &'static str,
        /// The most bytes the Forge column stores.
        max_bytes: usize,
        /// Every value over the limit, ordered by `named_by`.
        values: Vec<super::OversizedValue>,
    },
    /// A [`super::ByteLimit`] names a column (its `column` or its `named_by`) this import does not
    /// map: neither a column it copies nor one it derives in SQL. A mistake in the domain crate's
    /// import, refused before anything changes.
    #[error("a byte limit of the {legacy_table} import names {column}, which it does not map")]
    UnmappedByteLimit {
        /// The legacy table.
        legacy_table: String,
        /// The column named.
        column: &'static str,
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
    Database(DriverError),
}

impl From<DbErr> for LegacyImportError {
    fn from(error: DbErr) -> Self {
        Self::Database(DriverError::new(DriverStage::Operation, error))
    }
}

/// A migration reports `DbErr`: a failed statement passes the driver's own error through.
impl From<LegacyImportError> for DbErr {
    fn from(error: LegacyImportError) -> Self {
        match error {
            LegacyImportError::Database(error) => error.into_driver(),
            other @ (LegacyImportError::ForgeTable { .. }
            | LegacyImportError::TargetMissing { .. }
            | LegacyImportError::ShapeMismatch { .. }
            | LegacyImportError::DuplicateKeys { .. }
            | LegacyImportError::MissingParents { .. }
            | LegacyImportError::Conflicts { .. }
            | LegacyImportError::TooLong { .. }
            | LegacyImportError::UnmappedByteLimit { .. }
            | LegacyImportError::CountMismatch { .. }
            | LegacyImportError::Incomplete { .. }) => Self::Migration(other.to_string()),
        }
    }
}

/// `<named_by> '<row>' is <bytes> bytes` for each oversized value.
fn oversized(named_by: &str, values: &[super::OversizedValue]) -> String {
    values
        .iter()
        .map(|value| format!("{named_by} '{}' is {} bytes", value.row, value.bytes))
        .collect::<Vec<_>>()
        .join(", ")
}
