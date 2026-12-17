//! Why a [`super::TotpImport`] refused or failed.

use aster_forge_db::DbError;
use aster_forge_db_migration::{PreflightError, RefusalReport};
use aster_forge_utils::time::TimestampProblem;
use sea_orm_migration::prelude::DbErr;

use super::report::TotpImportReport;
use crate::accounts::import::AccountImportError;
use crate::mfa::MfaStoreError;
use crate::shared::report::error_summary;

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
    /// [`super::TotpImport::check`] could not read the product's legacy users, whose ids say which
    /// accounts the account import makes: the account import's own error.
    #[error("the legacy users a TOTP factor belongs to cannot be read")]
    LegacyUsers(#[source] AccountImportError),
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
            // The account import's own conversion: a failed statement keeps the driver's error.
            TotpImportError::LegacyUsers(error) => Self::from(error),
            other @ (TotpImportError::TargetMissing { .. }
            | TotpImportError::Refused(_)
            | TotpImportError::Clock(_)
            | TotpImportError::Store(_)
            | TotpImportError::Database(
                DbError::PastDeadline { .. } | DbError::Inferred { .. },
            )) => Self::Migration(other.report()),
        }
    }
}

/// A [`TotpImport::check`](super::TotpImport::check) that failed in a product's upgrade preflight
/// (what it refuses is its `Ok` answer): a failed statement is [`PreflightError::Database`], also
/// one that read the legacy users, and everything else is [`PreflightError::Unfit`]. `check` never
/// returns `TargetMissing`, `Refused` and `Store`: they belong to
/// [`run`](super::TotpImport::run), which no preflight can call.
impl From<TotpImportError> for PreflightError {
    fn from(error: TotpImportError) -> Self {
        match error {
            database @ TotpImportError::Database(_) => Self::Database(DbErr::from(database)),
            TotpImportError::LegacyUsers(error) => Self::from(error),
            unfit @ (TotpImportError::TargetMissing { .. }
            | TotpImportError::Refused(_)
            | TotpImportError::Clock(_)
            | TotpImportError::Store(_)) => Self::Unfit(Box::new(unfit)),
        }
    }
}

impl TotpImportError {
    /// `Display` and its causes, and for [`Self::Refused`] the refusals, one per line (the
    /// account and the problem), through `aster_forge_db_migration`'s [`RefusalReport`]: at most
    /// [`REFUSAL_REPORT_LINES`](aster_forge_db_migration::REFUSAL_REPORT_LINES) of them, then how
    /// many more.
    fn report(&self) -> String {
        let report = RefusalReport::new(error_summary(self));
        match self {
            Self::Refused(found) => report.list("  ", found.lines()),
            Self::TargetMissing { .. }
            | Self::Clock(_)
            | Self::Store(_)
            | Self::LegacyUsers(_)
            | Self::Database(_) => report,
        }
        .into_string()
    }
}

#[cfg(test)]
mod tests;
