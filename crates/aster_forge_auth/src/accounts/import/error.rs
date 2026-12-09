//! Why an [`super::AccountImport`] refused or failed.

use std::fmt::Write as _;

use aster_forge_db::DbError;
use sea_orm_migration::prelude::DbErr;

use super::report::{ImportProblem, ImportReport};
use crate::AccountId;

/// The most refusals a migration error lists; the rest are counted.
const REPORT_LINES: usize = 100;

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
            other => Self::Migration(other.report()),
        }
    }
}

impl AccountImportError {
    /// `Display` and its causes, and for [`Self::Refused`] the refusals, one per line, at most
    /// [`REPORT_LINES`] of them and then how many more the error holds.
    fn report(&self) -> String {
        let mut report = self.to_string();
        let mut cause = std::error::Error::source(self);
        while let Some(error) = cause {
            let _ = write!(report, ": {error}");
            cause = error.source();
        }
        if let Self::Refused(found) = self {
            for refusal in found.refused.iter().take(REPORT_LINES) {
                let _ = write!(report, "\n  {refusal}");
            }
            if let Some(more) = found.refused.len().checked_sub(REPORT_LINES)
                && more > 0
            {
                let _ = write!(report, "\n  and {more} more");
            }
        }
        report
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
