//! Why a [`super::TotpImport`] refused or failed.

use std::fmt::Write as _;

use aster_forge_db::DbError;
use aster_forge_utils::time::TimestampProblem;
use sea_orm_migration::prelude::DbErr;

use super::report::TotpImportReport;
use crate::mfa::MfaStoreError;

/// The most refusals a migration error lists; the rest are counted.
const REPORT_LINES: usize = 100;

/// Why [`super::TotpImport::run`] or [`super::TotpImport::check`] refused or failed. Nothing
/// changed, except after [`Self::Store`] in the write, which rolls back.
///
/// `Display` holds no secret. A product migration returns it as a `DbErr` with `?`: the
/// conversion lists the refusals (each account and its problem in words) in
/// `DbErr::Migration`, which reaches the operator through the startup error's
/// `operator_detail()`.
#[derive(Debug, thiserror::Error)]
pub enum TotpImportError {
    /// A table the import reads or writes does not exist: run the Forge migrations with the
    /// accounts and MFA sets first.
    #[error("table {table} does not exist; extend accounts::migrations() and mfa::migrations()")]
    TargetMissing {
        /// The table.
        table: &'static str,
    },
    /// Records were refused ([`TotpImportReport`]). Nothing changed.
    #[error("{} TOTP factor(s) refused", .0.refused.len())]
    Refused(Box<TotpImportReport>),
    /// The clock gives a time the import cannot use.
    #[error("the clock is outside the range the MFA store can use")]
    Clock(#[source] TimestampProblem),
    /// Writing a factor failed; the transaction rolled back.
    #[error("writing an imported TOTP factor failed")]
    Store(#[source] MfaStoreError),
    /// A database operation failed. The [`DbError`] (its `source()`) carries Forge's
    /// classification.
    #[error("the TOTP import's database operation failed")]
    Database(#[from] DbError),
}

impl From<DbErr> for TotpImportError {
    fn from(error: DbErr) -> Self {
        Self::Database(DbError::from(error))
    }
}

impl From<TotpImportError> for DbErr {
    fn from(error: TotpImportError) -> Self {
        match error {
            TotpImportError::Database(
                DbError::Driver(driver) | DbError::CommitOutcomeUnknown(driver),
            ) => driver.into_driver(),
            other => Self::Migration(other.report()),
        }
    }
}

impl TotpImportError {
    /// `Display` and its causes, and for [`Self::Refused`] the refusals, one per line (the
    /// account and the problem), at most [`REPORT_LINES`] of them and then how many more.
    fn report(&self) -> String {
        let mut report = self.to_string();
        let mut cause = std::error::Error::source(self);
        while let Some(error) = cause {
            let _ = write!(report, ": {error}");
            cause = error.source();
        }
        if let Self::Refused(found) = self {
            for refusal in found.refused.iter().take(REPORT_LINES) {
                let _ = write!(
                    report,
                    "\n  account {}: {}",
                    refusal.account, refusal.problem
                );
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
