//! Why an [`super::AccountImport`] refused or failed.

use aster_forge_db::DbError;
use aster_forge_db_migration::{PreflightError, RefusalReport};
use sea_orm_migration::prelude::DbErr;

use super::report::{ImportProblem, ImportReport};
use crate::AccountId;
use crate::shared::report::error_summary;

/// Why [`super::AccountImport::run`] or [`super::AccountImport::check`] refused or failed. Nothing
/// changed, except after [`Self::Database`] in the copy, which rolls back.
///
/// `Display` holds no stored value. A product migration returns it as a `DbErr` with `?`: the
/// conversion writes the refusals (each problem and its fix in words, usernames escaped, never an
/// address) into `DbErr::Migration`, which reaches the operator through the startup error's
/// `operator_detail()` only.
#[derive(Debug, thiserror::Error)]
pub enum AccountImportError {
    /// A configured table or column name is not a plain identifier: lowercase ASCII letters,
    /// digits and underscores, not starting with a digit, 1 to 63 bytes.
    #[error(
        "{name:?} is not a plain identifier (lowercase ASCII letters, digits and underscores, not \
         starting with a digit, 1 to 63 bytes)"
    )]
    InvalidName {
        /// The configured name.
        name: &'static str,
    },
    /// The legacy users table lacks columns the import reads (it still has `password_hash`, so
    /// it was not moved yet).
    #[error("legacy table {table} lacks the columns {missing:?}")]
    SourceShape {
        /// The legacy users table.
        table: &'static str,
        /// The columns it lacks.
        missing: Vec<&'static str>,
    },
    /// A table the import reads to judge or list the accounts does not exist.
    #[error("table {table} does not exist")]
    TableMissing {
        /// The table.
        table: &'static str,
    },
    /// The account table does not exist: the Forge migrations did not run first.
    #[error(
        "the account table does not exist; run the migrations through run_product_migrations \
         with accounts::migrations()"
    )]
    TargetMissing,
    /// Rows of other tables already reference accounts: an import that comes after the account
    /// import (identities, second factors) or the reshape already ran, so the account table is
    /// the truth now and copying the legacy table again would replace accounts under them. The
    /// account import is its own recorded product migration, first; when this appears it ran
    /// already, and the next migration continues. Nothing changed.
    #[error(
        "accounts are already referenced by {tables:?}: a later import already ran; do not run \
         the account import again, continue with the next migration"
    )]
    Referenced {
        /// Every table with a row referencing an account, by name.
        tables: Vec<String>,
    },
    /// The reshape found both the legacy users table and the profile table
    /// (`ACCOUNT_PROFILES_TABLE`): the product has a table of that name already. Nothing changed.
    #[error("both {users} and {profiles} exist; rename or drop {profiles}")]
    ProfilesTableExists {
        /// The legacy users table.
        users: &'static str,
        /// The profile table.
        profiles: &'static str,
    },
    /// The legacy table or the schema around it has what the reshape cannot carry. On `SQLite`
    /// (whose reshape rebuilds the table): a `CHECK`, a column collation, an `ON CONFLICT` clause,
    /// a deferrable or several-column foreign key, a generated column, a `WITHOUT ROWID` or
    /// `STRICT` table, or a view or another table's trigger that names the table. On `MySQL`: a
    /// foreign key from a moved column, or an index over a moved column that a kept column's
    /// foreign key needs. Each is listed in words; the product moves or drops them first. Nothing
    /// changed.
    #[error("the reshape of {table} cannot carry {what:?}; move or drop them first")]
    ReshapeUnsupported {
        /// The legacy users table.
        table: &'static str,
        /// What it cannot carry, in words.
        what: Vec<String>,
    },
    /// Legacy ids without an account (at most 100 listed): the account import did not run, or
    /// the legacy table gained rows after it. The reshape's key to the account table would refuse
    /// them. Nothing changed.
    #[error("{count} rows of {table} have no account; run the account import first", count = .ids.len())]
    MissingAccounts {
        /// The legacy users table.
        table: &'static str,
        /// The ids without an account, ascending.
        ids: Vec<i64>,
    },
    /// On `PostgreSQL`, other columns' defaults draw from the sequence of the legacy table's `id`,
    /// which the reshape drops (a profile's id is its account's). Every such column is listed
    /// (`schema.table.column`); the product gives them their own sequence first. Nothing changed.
    #[error(
        "the id sequence of {table} is also the default of {columns:?}; give them their own first"
    )]
    SequenceInUse {
        /// The legacy users table.
        table: &'static str,
        /// The other columns drawing from it.
        columns: Vec<String>,
    },
    /// On `SQLite`, foreign key enforcement is on: the table rebuild would delete or detach the
    /// product's rows that reference the legacy table. Run the reshape from a product migration
    /// (`run_product_migrations` turns enforcement off for them); it never changes the setting
    /// itself. Nothing changed.
    #[error(
        "foreign key enforcement is on; run the reshape from a product migration, which runs \
         with it off"
    )]
    ForeignKeysOn,
    /// On `SQLite`, triggers are defined on the legacy users table, which the table rebuild would
    /// drop. The product drops them (or moves them to the profile table) first. Nothing changed.
    #[error("{table} has triggers {triggers:?}, which the rebuild would drop; drop them first")]
    TriggersOnUsers {
        /// The legacy users table.
        table: &'static str,
        /// The triggers, by name.
        triggers: Vec<String>,
    },
    /// Legacy rows hold values no account can have; every one is listed in the report, with a
    /// fix where one can be proposed. Nothing changed.
    #[error("{} legacy account values cannot be imported; nothing changed", .0.refused.len())]
    Refused(Box<ImportReport>),
    /// A statement failed. The copy rolled back; a rerun copies again.
    #[error("importing the accounts failed in the database")]
    Database(#[from] DbError),
}

impl From<DbErr> for AccountImportError {
    fn from(error: DbErr) -> Self {
        Self::Database(DbError::from(error))
    }
}

/// A migration reports `DbErr`: a failed statement passes the driver's own error through, and a
/// refusal becomes `DbErr::Migration` listing the refused values.
impl From<AccountImportError> for DbErr {
    fn from(error: AccountImportError) -> Self {
        match error {
            AccountImportError::Database(
                DbError::Driver(driver) | DbError::CommitOutcomeUnknown(driver),
            ) => driver.into_driver(),
            other @ (AccountImportError::InvalidName { .. }
            | AccountImportError::SourceShape { .. }
            | AccountImportError::TableMissing { .. }
            | AccountImportError::TargetMissing
            | AccountImportError::Referenced { .. }
            | AccountImportError::ProfilesTableExists { .. }
            | AccountImportError::ReshapeUnsupported { .. }
            | AccountImportError::MissingAccounts { .. }
            | AccountImportError::SequenceInUse { .. }
            | AccountImportError::ForeignKeysOn
            | AccountImportError::TriggersOnUsers { .. }
            | AccountImportError::Refused(_)
            | AccountImportError::Database(
                DbError::PastDeadline { .. } | DbError::Inferred { .. },
            )) => Self::Migration(other.report()),
        }
    }
}

/// An [`AccountImport::check`](super::AccountImport::check) that failed in a product's upgrade
/// preflight (what it refuses is its `Ok` answer): a failed statement is
/// [`PreflightError::Database`], and an import that does not fit the database is
/// [`PreflightError::Unfit`]. The variants `check` never returns belong to
/// [`run`](super::AccountImport::run) and [`reshape`](super::AccountImport::reshape), which no
/// preflight can call.
impl From<AccountImportError> for PreflightError {
    fn from(error: AccountImportError) -> Self {
        match error {
            database @ AccountImportError::Database(_) => Self::Database(DbErr::from(database)),
            unfit @ (AccountImportError::InvalidName { .. }
            | AccountImportError::SourceShape { .. }
            | AccountImportError::TableMissing { .. }
            | AccountImportError::TargetMissing
            | AccountImportError::Referenced { .. }
            | AccountImportError::ProfilesTableExists { .. }
            | AccountImportError::ReshapeUnsupported { .. }
            | AccountImportError::MissingAccounts { .. }
            | AccountImportError::SequenceInUse { .. }
            | AccountImportError::ForeignKeysOn
            | AccountImportError::TriggersOnUsers { .. }
            | AccountImportError::Refused(_)) => Self::Unfit(Box::new(unfit)),
        }
    }
}

impl AccountImportError {
    /// `Display` and its causes, and for [`Self::Refused`] the refusals, one per line, through
    /// `aster_forge_db_migration`'s [`RefusalReport`]: at most
    /// [`REFUSAL_REPORT_LINES`](aster_forge_db_migration::REFUSAL_REPORT_LINES) of them, then how
    /// many more the error holds, control characters escaped.
    fn report(&self) -> String {
        let report = RefusalReport::new(error_summary(self));
        match self {
            Self::Refused(found) => report.list("  ", &found.refused),
            Self::InvalidName { .. }
            | Self::SourceShape { .. }
            | Self::TableMissing { .. }
            | Self::TargetMissing
            | Self::Referenced { .. }
            | Self::ProfilesTableExists { .. }
            | Self::ReshapeUnsupported { .. }
            | Self::MissingAccounts { .. }
            | Self::SequenceInUse { .. }
            | Self::ForeignKeysOn
            | Self::TriggersOnUsers { .. }
            | Self::Database(_) => report,
        }
        .into_string()
    }
}

/// Why [`super::AccountImport::fix`] changed nothing.
#[derive(Debug, thiserror::Error)]
pub enum AccountFixError {
    /// A configured name is not a plain identifier (as [`AccountImportError::InvalidName`]).
    #[error("{name:?} is not a plain identifier")]
    InvalidName {
        /// The configured name.
        name: &'static str,
    },
    /// The legacy users table is gone or was moved (it has no `password_hash`): the accounts are
    /// in the account table now, and changes go through the account store.
    #[error("the legacy users table was already moved into the account table")]
    AlreadyMoved,
    /// No legacy row has this id.
    #[error("no legacy account {account}")]
    NotFound {
        /// The id given.
        account: AccountId,
    },
    /// The new value would be refused by the import too.
    #[error("the new value would be refused: {problem:?}")]
    Refused {
        /// Why.
        problem: ImportProblem,
    },
    /// The clock gave a time no backend stores (a host clock beyond the year 9999 or before
    /// 1970).
    #[error("the clock gave an unstorable time: {0}")]
    Clock(aster_forge_utils::time::TimestampProblem),
    /// [`super::AccountFix::NewPublicId`] for a product that keeps no public id (the import
    /// generates them).
    #[error("this product keeps no public id; the import generates one per account")]
    NoPublicId,
    /// A statement failed; nothing changed.
    #[error("fixing the legacy account failed in the database")]
    Database(#[from] DbError),
}

impl From<DbErr> for AccountFixError {
    fn from(error: DbErr) -> Self {
        Self::Database(DbError::from(error))
    }
}

#[cfg(test)]
mod tests;
