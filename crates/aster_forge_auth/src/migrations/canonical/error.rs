//! Why [`super::CanonicalColumns::run`] refused or failed, and what a refusal lists.

use std::fmt::{self, Write as _};

use aster_forge_db::DbError;
use aster_forge_validation::ValidationError;
use sea_orm_migration::prelude::DbErr;

/// Why [`super::CanonicalColumns::run`] refused or failed. Every variant but
/// [`Self::Database`] leaves the table unchanged.
///
/// `Display` holds no stored value. A product migration returns it as a `DbErr` with `?`: the
/// conversion writes the full report, every listed row with its key and stored value, into
/// `DbErr::Migration`, which reaches the operator through the startup error's
/// `operator_detail()` only.
#[derive(Debug, thiserror::Error)]
pub enum CanonicalColumnsError {
    /// A configured table, key or column name is not a plain identifier: ASCII letters, digits
    /// and underscores, not starting with a digit, 1 to 63 bytes.
    #[error(
        "{name:?} is not a plain identifier (ASCII letters, digits and underscores, not starting \
         with a digit, 1 to 63 bytes)"
    )]
    InvalidName {
        /// The configured name.
        name: &'static str,
    },
    /// No column was configured.
    #[error("no column to canonicalize is configured")]
    NoColumns,
    /// A column is configured twice, or is the key (compared without ASCII case).
    #[error("column {column} is configured twice or is the key")]
    DuplicateColumn {
        /// The repeated column.
        column: &'static str,
    },
    /// The table does not exist.
    #[error("table {table} does not exist")]
    TableMissing {
        /// The table.
        table: &'static str,
    },
    /// The key or a configured column does not exist.
    #[error("column {column} of table {table} does not exist")]
    ColumnMissing {
        /// The table.
        table: &'static str,
        /// The missing column.
        column: &'static str,
    },
    /// Stored values do not parse, or rows of a unique column share a canonical value. Every one
    /// is listed, in configuration order, then by key; nothing changed. Nothing is fixed
    /// automatically: the operator corrects or renames the listed rows and starts again.
    #[error(
        "{table} holds {} values that do not parse and {} canonical values several rows share; \
         nothing changed",
        .unparsable.len(),
        .collisions.len()
    )]
    Refused {
        /// The table.
        table: &'static str,
        /// Every value that does not parse.
        unparsable: Vec<UnparsableValue>,
        /// Every canonical value two or more rows of a unique column share.
        collisions: Vec<CanonicalCollision>,
    },
    /// A `MySQL` column is not byte-exact yet, and this helper cannot make it so without changing
    /// what the column is. Nothing changed.
    #[error("MySQL column {table}.{column} cannot be made byte-exact: {problem}")]
    UnsupportedMysqlColumn {
        /// The table.
        table: &'static str,
        /// The column.
        column: &'static str,
        /// What stands in the way.
        problem: MysqlColumnProblem,
    },
    /// A statement failed. The `DbError` carries Forge's classification; its driver text stays
    /// hidden. After a `MySQL` collation change the rewrite may not have run: a rerun completes
    /// it.
    #[error("canonicalizing the stored values failed in the database")]
    Database(#[from] DbError),
}

impl From<DbErr> for CanonicalColumnsError {
    fn from(error: DbErr) -> Self {
        Self::Database(DbError::from(error))
    }
}

/// A migration reports `DbErr`: a failed statement passes the driver's own error through, and
/// anything else becomes `DbErr::Migration` with the full report, listed values included.
impl From<CanonicalColumnsError> for DbErr {
    fn from(error: CanonicalColumnsError) -> Self {
        match error {
            CanonicalColumnsError::Database(DbError::Driver(driver)) => driver.into_driver(),
            other => Self::Migration(other.report()),
        }
    }
}

impl CanonicalColumnsError {
    /// `Display`, and for [`Self::Refused`] every listed row, one per line. Stored values are
    /// written escaped (`{:?}`), so a value with a line break cannot forge a line.
    fn report(&self) -> String {
        let mut report = self.to_string();
        if let Self::Refused {
            unparsable,
            collisions,
            ..
        } = self
        {
            report.push_str(
                ". Correct or rename the listed rows (canonical values are what Forge's parsers \
                 produce), then start again",
            );
            for value in unparsable {
                // Writing to a String cannot fail.
                let _ = write!(
                    report,
                    "\n- {} of key {}: {:?} does not parse ({}: {})",
                    value.column,
                    value.key,
                    value.stored,
                    value.problem.kind(),
                    value.problem.message()
                );
            }
            for collision in collisions {
                let _ = write!(
                    report,
                    "\n- {} {:?} is the canonical value of",
                    collision.column, collision.canonical
                );
                for (index, row) in collision.rows.iter().enumerate() {
                    let separator = if index == 0 { "" } else { "," };
                    let _ = write!(report, "{separator} key {} ({:?})", row.key, row.stored);
                }
            }
        }
        report
    }
}

/// A stored value that does not parse. `Debug` leaves the value out.
#[derive(Clone, PartialEq, Eq)]
pub struct UnparsableValue {
    /// The row's key.
    pub key: i64,
    /// The column.
    pub column: &'static str,
    /// The stored value. Personal data: for the operator fixing the row, never for logs.
    pub stored: String,
    /// Why it does not parse ([`ValidationError::kind`]); it holds no value.
    pub problem: ValidationError,
}

impl fmt::Debug for UnparsableValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UnparsableValue")
            .field("key", &self.key)
            .field("column", &self.column)
            .field("problem", &self.problem.kind())
            .finish_non_exhaustive()
    }
}

/// A canonical value two or more rows of a unique column share. `Debug` leaves the values out.
#[derive(Clone, PartialEq, Eq)]
pub struct CanonicalCollision {
    /// The column.
    pub column: &'static str,
    /// The shared canonical value. Personal data: for the operator, never for logs.
    pub canonical: String,
    /// The rows sharing it, by key.
    pub rows: Vec<StoredValue>,
}

impl fmt::Debug for CanonicalCollision {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CanonicalCollision")
            .field("column", &self.column)
            .field("rows", &self.rows)
            .finish_non_exhaustive()
    }
}

/// One row of a [`CanonicalCollision`]. `Debug` leaves the value out.
#[derive(Clone, PartialEq, Eq)]
pub struct StoredValue {
    /// The row's key.
    pub key: i64,
    /// The stored value. Personal data: for the operator, never for logs.
    pub stored: String,
}

impl fmt::Debug for StoredValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StoredValue")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

/// Why a `MySQL` column cannot be made byte-exact by [`super::CanonicalColumns::run`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MysqlColumnProblem {
    /// The column is not a `varchar` (the canonical forms are bounded strings, and
    /// `aster_forge_db_migration::ddl::binary_key` is a `varchar`).
    NotVarchar,
    /// The column has a default, which the rewritten definition would drop.
    HasDefault,
    /// The column has extra attributes (generated, `ON UPDATE`, invisible), which the rewritten
    /// definition would drop.
    HasExtraAttributes,
}

impl MysqlColumnProblem {
    /// The problem as a static `snake_case` string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotVarchar => "not_varchar",
            Self::HasDefault => "has_default",
            Self::HasExtraAttributes => "has_extra_attributes",
        }
    }
}

impl fmt::Display for MysqlColumnProblem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::NotVarchar => "it is not a varchar",
            Self::HasDefault => "it has a default the new definition would drop",
            Self::HasExtraAttributes => {
                "it has extra attributes (generated, ON UPDATE, invisible) the new definition \
                 would drop"
            }
        })
    }
}
