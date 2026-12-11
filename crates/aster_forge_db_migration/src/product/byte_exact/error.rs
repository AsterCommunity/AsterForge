//! Why [`super::ByteExactColumns`] refused or failed.

use std::fmt;

use aster_forge_db::DbError;
use sea_orm_migration::prelude::DbErr;

/// Why [`super::ByteExactColumns::prepare`] refused or [`super::PreparedByteExact::apply`]
/// failed. Every error from `prepare` leaves the schema as it was.
#[derive(Debug, thiserror::Error)]
pub enum ByteExactColumnsError {
    /// A configured table or column name is not a plain identifier: ASCII letters, digits and
    /// underscores, not starting with a digit, 1 to 63 bytes.
    #[error(
        "{name:?} is not a plain identifier (ASCII letters, digits and underscores, not starting \
         with a digit, 1 to 63 bytes)"
    )]
    InvalidName {
        /// The configured name.
        name: &'static str,
    },
    /// No table, or a table without columns, was configured.
    #[error("no column to make byte-exact is configured")]
    NoColumns,
    /// A table is configured twice (compared without ASCII case).
    #[error("table {table} is configured twice")]
    DuplicateTable {
        /// The repeated table.
        table: &'static str,
    },
    /// A column is configured twice in its table (compared without ASCII case).
    #[error("column {column} of table {table} is configured twice")]
    DuplicateColumn {
        /// The table.
        table: &'static str,
        /// The repeated column.
        column: &'static str,
    },
    /// The table does not exist.
    #[error("table {table} does not exist")]
    TableMissing {
        /// The table.
        table: &'static str,
    },
    /// A configured column does not exist.
    #[error("column {column} of table {table} does not exist")]
    ColumnMissing {
        /// The table.
        table: &'static str,
        /// The missing column.
        column: &'static str,
    },
    /// A `MySQL` column is not byte-exact yet, and this helper cannot make it so. Nothing
    /// changed.
    #[error("MySQL column {table}.{column} cannot be made byte-exact: {problem}")]
    Unsupported {
        /// The table.
        table: &'static str,
        /// The column.
        column: &'static str,
        /// What stands in the way.
        problem: ByteExactProblem,
    },
    /// A statement failed. The `DbError` carries Forge's classification; its driver text stays
    /// hidden. After `apply` failed, the tables before the failing one are done and a rerun
    /// completes the work.
    #[error("making columns byte-exact failed in the database")]
    Database(#[from] DbError),
}

impl From<DbErr> for ByteExactColumnsError {
    fn from(error: DbErr) -> Self {
        Self::Database(DbError::from(error))
    }
}

/// A migration reports `DbErr`: a failed statement passes the driver's own error through, and
/// anything else becomes `DbErr::Migration` with the error's text.
impl From<ByteExactColumnsError> for DbErr {
    fn from(error: ByteExactColumnsError) -> Self {
        match error {
            ByteExactColumnsError::Database(
                DbError::Driver(driver) | DbError::CommitOutcomeUnknown(driver),
            ) => driver.into_driver(),
            other @ (ByteExactColumnsError::InvalidName { .. }
            | ByteExactColumnsError::NoColumns
            | ByteExactColumnsError::DuplicateTable { .. }
            | ByteExactColumnsError::DuplicateColumn { .. }
            | ByteExactColumnsError::TableMissing { .. }
            | ByteExactColumnsError::ColumnMissing { .. }
            | ByteExactColumnsError::Unsupported { .. }
            | ByteExactColumnsError::Database(
                DbError::PastDeadline { .. } | DbError::Inferred { .. },
            )) => Self::Migration(other.to_string()),
        }
    }
}

/// Why a `MySQL` column cannot be made byte-exact by [`super::ByteExactColumns`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ByteExactProblem {
    /// The column is not a `char`, `varchar` or `text` column.
    NotAString,
    /// The column's character set is not `utf8mb4`: converting it is a change of its own (index
    /// lengths, values that do not convert), which this helper does not make.
    NotUtf8mb4,
    /// The column is on either side of a foreign key, whose two columns must share one
    /// collation: altering one side alone fails, so the product changes the key itself.
    ForeignKey,
    /// The column is in a `FULLTEXT` index with a column that is neither listed nor byte-exact:
    /// every column of a `FULLTEXT` index shares one collation, so list them together.
    FulltextPartner,
    /// `SHOW CREATE TABLE` does not print the column as this helper reads it, so it cannot keep
    /// the column's definition: the session runs with `sql_mode` `ANSI_QUOTES` or with
    /// `sql_quote_show_create` off, so names are not quoted with backticks.
    DefinitionUnreadable,
}

impl ByteExactProblem {
    /// The problem as a static `snake_case` string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotAString => "not_a_string",
            Self::NotUtf8mb4 => "not_utf8mb4",
            Self::ForeignKey => "foreign_key",
            Self::FulltextPartner => "fulltext_partner",
            Self::DefinitionUnreadable => "definition_unreadable",
        }
    }
}

impl fmt::Display for ByteExactProblem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::NotAString => "it is not a char, varchar or text column",
            Self::NotUtf8mb4 => "its character set is not utf8mb4",
            Self::ForeignKey => "it is part of a foreign key",
            Self::FulltextPartner => {
                "it shares a FULLTEXT index with a column that is not listed and not byte-exact"
            }
            Self::DefinitionUnreadable => {
                "SHOW CREATE TABLE does not print it with backticks (check sql_mode ANSI_QUOTES \
                 and sql_quote_show_create)"
            }
        })
    }
}
