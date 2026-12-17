//! What a [`super::TotpImport`] refused: each account and its problem, never a secret.

use aster_forge_db_migration::{RefusalReport, RefusedCheck};
use aster_forge_utils::time::TimestampProblem;

use crate::AccountId;

/// Why one factor was refused, and what the operator does about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TotpImportProblem {
    /// Another record names the same account: the product's table holds two active factors for
    /// it. Keep one and remove the other from the records.
    Duplicate,
    /// No live account has this id: the product has no such user, the account was deleted, or
    /// [`TotpImport::run`](super::TotpImport::run) ran before the account import. Leave the factor
    /// out, or run the account import first.
    UnknownAccount,
    /// The account already has an active Forge secret: a factor was enrolled through Forge
    /// before the import. Leave this record out.
    FactorExists,
    /// The decrypted secret is outside
    /// [`MIN_TOTP_SECRET_BYTES`](crate::mfa::MIN_TOTP_SECRET_BYTES)`..=`[`MAX_TOTP_SECRET_BYTES`](crate::mfa::MAX_TOTP_SECRET_BYTES):
    /// it was decrypted with the wrong key or context, or the row is damaged. The user enrols
    /// again; leave the record out.
    SecretSize {
        /// Its length in bytes.
        bytes: usize,
    },
    /// When the factor was enabled is a time no backend stores the same way
    /// ([`aster_forge_utils::time::storable`]). Correct the product's row.
    EnabledAt(TimestampProblem),
    /// The replay mark lies after the latest step a code can be accepted for now: it would block
    /// every code until then. The product's clock or its used-step records are wrong; pass the
    /// latest step it really accepted, or `None` after stopping its TOTP verification.
    StepAfterTheWindow,
}

impl std::fmt::Display for TotpImportProblem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Duplicate => formatter.write_str("another record names this account; keep one"),
            Self::UnknownAccount => formatter.write_str(
                "no live account has this id; leave its factor out, or run the account import \
                     first if it has not run",
            ),
            Self::FactorExists => {
                formatter.write_str("the account already has a Forge TOTP factor; leave it out")
            }
            Self::SecretSize { bytes } => write!(
                formatter,
                "the decrypted secret is {bytes} bytes, outside 16 to 64; check the product's key \
                 and context"
            ),
            Self::EnabledAt(problem) => write!(formatter, "the enabled-at time {problem}"),
            Self::StepAfterTheWindow => formatter
                .write_str("the replay mark lies after the current window; check the clock"),
        }
    }
}

/// One refused factor: the account and the problem.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TotpRefusal {
    /// The account.
    pub account: AccountId,
    /// Why.
    pub problem: TotpImportProblem,
}

/// What [`super::TotpImport::check`] answers. Nothing changed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use = "a refused import must stop the upgrade"]
pub enum TotpImportCheck {
    /// Every record's account has an active Forge secret: the import ran before, and does nothing.
    AlreadyImported,
    /// The import would write every record.
    Importable,
    /// The import would refuse: the product pushes it into its preflight's `PreflightRefusal`, or
    /// its command line prints [`TotpRefusals::import_report`].
    Refused(TotpRefusals),
}

/// The factors an import refuses, never none.
///
/// It holds account ids and problems, never a secret. The operator's report
/// ([`RefusedCheck::report`]) lists each account with its problem.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{} TOTP factor(s) refused", .report.refused.len())]
pub struct TotpRefusals {
    report: TotpImportReport,
}

impl TotpRefusals {
    /// `report` refuses at least one factor.
    pub(super) const fn new(report: TotpImportReport) -> Self {
        Self { report }
    }

    /// Every refused factor, for the operator's tool.
    #[must_use]
    pub const fn import_report(&self) -> &TotpImportReport {
        &self.report
    }
}

impl RefusedCheck for TotpRefusals {
    fn report(&self) -> RefusalReport {
        RefusalReport::new(self.to_string()).list("  ", self.report.lines())
    }
}

/// What a [`super::TotpImport`] refuses: every refused factor, in the records' order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TotpImportReport {
    /// The refused factors.
    pub refused: Vec<TotpRefusal>,
}

impl TotpImportReport {
    /// Whether the import would write every record: what [`TotpImportCheck`] tells a product.
    pub(super) fn is_importable(&self) -> bool {
        self.refused.is_empty()
    }

    /// One line per refused factor, for the operator.
    pub(super) fn lines(&self) -> impl Iterator<Item = String> + '_ {
        self.refused
            .iter()
            .map(|refusal| format!("account {}: {}", refusal.account, refusal.problem))
    }
}
