//! Why [`super::NameKeyColumns`] refused or failed, and what a refusal lists.

use std::fmt;

use aster_forge_db::DbError;
use sea_orm_migration::prelude::DbErr;

use crate::{RefusalReport, RefusedCheck};

/// Why [`super::NameKeyColumns::check`] failed, or [`super::NameKeyColumns::fill`] refused or
/// failed. Every error leaves the keys as they were.
///
/// `Display` holds no stored name. A product migration returns it as a `DbErr` with `?`: the
/// conversion writes the full report, every listed row with its id and stored name, into
/// `DbErr::Migration`, which reaches the operator through the startup error's
/// `operator_detail()` only. A product that wants its own report (paths instead of ids) matches
/// [`Self::Refused`] first.
#[derive(Debug, thiserror::Error)]
pub enum NameKeyColumnsError {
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
    /// No table was configured.
    #[error("no table with name keys is configured")]
    NoTables,
    /// A table is configured twice (compared without ASCII case).
    #[error("table {table} is configured twice")]
    DuplicateTable {
        /// The repeated table.
        table: &'static str,
    },
    /// The id, name and key columns of a table are not three different columns (compared
    /// without ASCII case).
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
    /// Two rows share an id: the id column does not identify one row.
    #[error("id {id} of table {table} identifies more than one row")]
    IdNotUnique {
        /// The table.
        table: &'static str,
        /// The shared id.
        id: i64,
    },
    /// [`super::NameKeyColumns::fill`] found rows sharing a key within their scope; no key was
    /// written. [`super::NameKeyColumns::check`] returns the same refusal as its answer.
    #[error("{0}; no key was written")]
    Refused(NameKeyRefusal),
    /// A statement failed. The `DbError` carries Forge's classification; its driver text stays
    /// hidden.
    #[error("filling the name keys failed in the database")]
    Database(#[from] DbError),
}

impl From<DbErr> for NameKeyColumnsError {
    fn from(error: DbErr) -> Self {
        Self::Database(DbError::from(error))
    }
}

/// A migration reports `DbErr`: a failed statement passes the driver's own error through, and
/// anything else becomes `DbErr::Migration` with the full report, listed names included.
impl From<NameKeyColumnsError> for DbErr {
    fn from(error: NameKeyColumnsError) -> Self {
        match error {
            NameKeyColumnsError::Database(
                DbError::Driver(driver) | DbError::CommitOutcomeUnknown(driver),
            ) => driver.into_driver(),
            other @ (NameKeyColumnsError::InvalidName { .. }
            | NameKeyColumnsError::NoTables
            | NameKeyColumnsError::DuplicateTable { .. }
            | NameKeyColumnsError::DuplicateColumn { .. }
            | NameKeyColumnsError::TableMissing { .. }
            | NameKeyColumnsError::ColumnMissing { .. }
            | NameKeyColumnsError::IdNotUnique { .. }
            | NameKeyColumnsError::Refused(_)
            | NameKeyColumnsError::Database(
                DbError::PastDeadline { .. } | DbError::Inferred { .. },
            )) => Self::Migration(other.report()),
        }
    }
}

impl NameKeyColumnsError {
    /// `Display`, and for [`Self::Refused`] the refusal's report.
    fn report(&self) -> String {
        match self {
            Self::Refused(refusal) => refusal.report_under(self).into_string(),
            other @ (Self::InvalidName { .. }
            | Self::NoTables
            | Self::DuplicateTable { .. }
            | Self::DuplicateColumn { .. }
            | Self::TableMissing { .. }
            | Self::ColumnMissing { .. }
            | Self::IdNotUnique { .. }
            | Self::Database(_)) => other.to_string(),
        }
    }
}

/// Rows that share a name key within their scope: every group, in table order, then by its
/// lowest id. Nothing is renamed automatically: the operator renames the listed rows with the
/// running release and starts again. `Display` holds no stored name.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{} groups of rows share a name key within their scope", .collisions.len())]
pub struct NameKeyRefusal {
    /// Every group of rows sharing a key within a scope.
    pub collisions: Vec<NameKeyCollision>,
}

/// The listed groups: at most [`crate::REFUSAL_REPORT_LINES`] groups and 20 rows of each, then
/// how many more the refusal holds. Stored names are written escaped (`{:?}`).
impl RefusedCheck for NameKeyRefusal {
    fn report(&self) -> RefusalReport {
        self.report_under(self)
    }
}

impl NameKeyRefusal {
    /// The report under `summary`: the refusal's own `Display`, or the error's, which adds that
    /// `fill` wrote no key.
    fn report_under(&self, summary: &impl fmt::Display) -> RefusalReport {
        RefusalReport::new(format!(
            "{summary}. Rename the listed rows so that their names differ in more than case and \
             Unicode form, then start again"
        ))
        .list("- ", self.collisions.iter().map(CollisionLine))
    }
}

/// The most rows of one group a [`NameKeyRefusal`]'s report writes.
pub(super) const REPORT_ROWS: usize = 20;

/// One group's line of the report: its table and scope, then its rows, at most [`REPORT_ROWS`]
/// of them, then how many more. Private: it writes stored names, which only the report may.
struct CollisionLine<'a>(&'a NameKeyCollision);

impl fmt::Display for CollisionLine<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let collision = self.0;
        write!(
            formatter,
            "{} scope {:?}:",
            collision.table, collision.scope
        )?;
        for (index, row) in collision.rows.iter().take(REPORT_ROWS).enumerate() {
            let separator = if index == 0 { "" } else { "," };
            write!(formatter, "{separator} id {} ({:?})", row.id, row.name)?;
        }
        if let Some(more) = collision
            .rows
            .len()
            .checked_sub(REPORT_ROWS)
            .filter(|more| *more > 0)
        {
            write!(formatter, ", and {more} more rows")?;
        }
        Ok(())
    }
}

/// Rows of one table that share a name key within one scope. `Debug` leaves the names out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NameKeyCollision {
    /// The table.
    pub table: &'static str,
    /// The scope's values, in the order of [`super::NameKeyTable::scope`] (empty without scope).
    pub scope: Vec<i64>,
    /// The rows, by id.
    pub rows: Vec<NamedRow>,
}

/// One row of a [`NameKeyCollision`]. `Debug` leaves the name out.
#[derive(Clone, PartialEq, Eq)]
pub struct NamedRow {
    /// The row's id.
    pub id: i64,
    /// The stored name. Personal data: for the operator renaming the row, never for logs.
    pub name: String,
}

impl fmt::Debug for NamedRow {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NamedRow")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}
