//! What a [`super::TotpImport`] refused: each account and its problem, never a secret.

use aster_forge_utils::time::TimestampProblem;

use crate::shared::AccountId;

/// Why one factor was refused, and what the operator does about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TotpImportProblem {
    /// Another record names the same account: the product's table holds two active factors for
    /// it. Keep one and remove the other from the records.
    Duplicate,
    /// No live account has this id: the account import did not copy it, or it was deleted. Run
    /// the account import first; for a deleted account, leave its factor out.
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
            Self::UnknownAccount => {
                formatter.write_str("no live account has this id; run the account import first")
            }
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

/// What [`super::TotpImport::check`] found: every refused factor, in the records' order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TotpImportReport {
    /// The refused factors.
    pub refused: Vec<TotpRefusal>,
}

impl TotpImportReport {
    /// Whether the import would write every record.
    #[must_use]
    pub fn is_importable(&self) -> bool {
        self.refused.is_empty()
    }
}
