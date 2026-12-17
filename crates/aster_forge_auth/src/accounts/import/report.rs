//! What [`super::AccountImport::check`] finds: the rows it refuses, with the change that would let
//! each through, and the accounts whose address nobody confirmed.
//!
//! Every type here is data for the operator's tool, never for a log: usernames and addresses are
//! personal data. `Debug` leaves addresses out; `Display` describes a problem and its fix in words
//! and names no address. The product renders the command line of a fix from [`AccountFix`].

use std::fmt;

use aster_forge_db_migration::{RefusalReport, RefusedCheck};
use aster_forge_validation::ValidationErrorKind;

use crate::AccountId;
use crate::accounts::{AccountStatus, StandingKind};

/// The column of a legacy row that an import refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ImportField {
    /// The username.
    Username,
    /// The email address.
    Email,
    /// The status.
    Status,
    /// The session version.
    SessionVersion,
    /// The public id (only when the product keeps one, [`super::PublicIdSource::Column`]).
    PublicId,
}

impl ImportField {
    /// The field in words.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Username => "username",
            Self::Email => "email address",
            Self::Status => "status",
            Self::SessionVersion => "session version",
            Self::PublicId => "public id",
        }
    }
}

/// Why a legacy value cannot become an account's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportProblem {
    /// It does not parse under the product's rules (the username policy, or Forge's address
    /// parser); the kind says how.
    Unparsable(ValidationErrorKind),
    /// Its canonical form is another row's: `by` is the lowest id holding it, which keeps it.
    Taken {
        /// The account that keeps the value.
        by: AccountId,
    },
    /// A status the account table does not know.
    UnknownStatus,
    /// A session version below 1.
    BelowOne,
    /// A session version at the largest one: the import moves every version on by one, so that
    /// every token of the old sessions ends.
    AtTheLargest,
    /// Not a version 4 UUID in 32 lowercase hexadecimal digits.
    NotAPublicId,
}

/// A change to one legacy row that [`super::AccountImport::fix`] applies before the upgrade, so
/// nobody edits the database by hand. `Debug` leaves the username and the address out.
#[derive(Clone, PartialEq, Eq)]
pub enum AccountFix {
    /// Rename the account. The name is parsed with the product's policy.
    Username(String),
    /// Change the address. It is parsed as an address.
    Email(String),
    /// Set the status.
    Status(AccountStatus),
    /// Give the account a new public id (its sessions end).
    NewPublicId,
    /// Set the session version to 1 (its sessions end).
    ResetSessionVersion,
}

impl AccountFix {
    /// The field this fix changes.
    #[must_use]
    pub const fn field(&self) -> ImportField {
        match self {
            Self::Username(_) => ImportField::Username,
            Self::Email(_) => ImportField::Email,
            Self::Status(_) => ImportField::Status,
            Self::NewPublicId => ImportField::PublicId,
            Self::ResetSessionVersion => ImportField::SessionVersion,
        }
    }
}

impl fmt::Debug for AccountFix {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Username(_) => formatter.write_str("Username(..)"),
            Self::Email(_) => formatter.write_str("Email(..)"),
            Self::Status(status) => formatter.debug_tuple("Status").field(status).finish(),
            Self::NewPublicId => formatter.write_str("NewPublicId"),
            Self::ResetSessionVersion => formatter.write_str("ResetSessionVersion"),
        }
    }
}

/// One legacy row's value that the import refuses, and a fix when one can be proposed. An address
/// gets no proposal: only its owner knows the right one.
#[derive(Clone, PartialEq, Eq)]
pub struct ImportRefusal {
    /// The account (the legacy row's id, which the account keeps).
    pub account: AccountId,
    /// The refused column.
    pub field: ImportField,
    /// The stored value, as text. Personal data: for the operator's tool only.
    pub stored: String,
    /// Why it is refused.
    pub problem: ImportProblem,
    /// A change that would let the row through, when one can be proposed. The field's fix is
    /// always possible: [`AccountFix::field`] of any fix for this refusal is [`Self::field`].
    pub proposed: Option<AccountFix>,
}

impl fmt::Debug for ImportRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ImportRefusal")
            .field("account", &self.account)
            .field("field", &self.field)
            .field("problem", &self.problem)
            .field("proposed", &self.proposed)
            .finish_non_exhaustive()
    }
}

/// The problem and its fix in words. A username or other value is quoted escaped (`{:?}`), so a
/// value with a line break cannot forge a line; an address is never written.
impl fmt::Display for ImportRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "account {}: ", self.account)?;
        let field = self.field.as_str();
        if self.field == ImportField::Email {
            write!(formatter, "its {field}")?;
        } else {
            write!(formatter, "{field} {:?}", self.stored)?;
        }
        match self.problem {
            ImportProblem::Unparsable(kind) => write!(formatter, " does not parse ({kind})")?,
            ImportProblem::Taken { by } => write!(formatter, " is also account {by}'s")?,
            ImportProblem::UnknownStatus => formatter.write_str(" is not active or disabled")?,
            ImportProblem::BelowOne => formatter.write_str(" is below 1")?,
            ImportProblem::AtTheLargest => formatter.write_str(" is the largest version")?,
            ImportProblem::NotAPublicId => {
                formatter.write_str(" is not a version 4 UUID in 32 lowercase hex digits")?;
            }
        }
        match &self.proposed {
            Some(AccountFix::Username(name)) => write!(formatter, "; rename it, e.g. to {name:?}"),
            Some(AccountFix::Status(status)) => {
                write!(formatter, "; set it to {}", status.as_str())
            }
            Some(AccountFix::NewPublicId) => formatter.write_str("; give it a new public id"),
            Some(AccountFix::ResetSessionVersion) => formatter.write_str("; reset it to 1"),
            Some(AccountFix::Email(_)) | None => match self.field {
                ImportField::Username => formatter.write_str("; rename it"),
                ImportField::Email => formatter.write_str("; set another address"),
                ImportField::Status => formatter.write_str("; choose active or disabled"),
                ImportField::SessionVersion => formatter.write_str("; reset it to 1"),
                ImportField::PublicId => formatter.write_str("; give it a new public id"),
            },
        }
    }
}

/// A product table whose rows of an account the preflight counts (passkeys, app passwords).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CredentialCount {
    /// The product's label, as given to [`super::AccountImport::listed_credentials`].
    pub label: &'static str,
    /// The account's rows in that table.
    pub count: u64,
}

/// An account nobody confirmed the address of (`email_verified_at` is `NULL`), with what it can
/// sign in with today. Whoever owns the address can reset it after the upgrade, so the operator
/// corrects wrong addresses first. `Debug` leaves the username and the address out.
#[derive(Clone, PartialEq, Eq)]
pub struct UnverifiedAccount {
    /// The account.
    pub account: AccountId,
    /// The stored username.
    pub username: String,
    /// The stored address. Personal data: for the operator's tool only.
    pub email: String,
    /// What it becomes: [`StandingKind::Unchecked`] with a linked identity (its password hash is
    /// dropped: no password signs in to it today), [`StandingKind::AwaitingActivation`] without
    /// (password kept; activation, a reset or an administrator opens it).
    pub standing: StandingKind,
    /// Its linked external identities.
    pub linked_identities: u64,
    /// Its rows in each listed credential table, in the order they were listed.
    pub credentials: Vec<CredentialCount>,
}

impl fmt::Debug for UnverifiedAccount {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UnverifiedAccount")
            .field("account", &self.account)
            .field("standing", &self.standing)
            .field("linked_identities", &self.linked_identities)
            .field("credentials", &self.credentials)
            .finish_non_exhaustive()
    }
}

/// What [`super::AccountImport::check`] answers. Nothing changed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use = "a refused import must stop the upgrade"]
pub enum AccountImportCheck {
    /// The legacy table is gone or has no `password_hash`: it was moved (or never existed), and
    /// the import does nothing.
    AlreadyMoved,
    /// The import would run. The report lists the accounts without a confirmed address.
    Importable(ImportReport),
    /// The import would refuse: the product pushes it into its preflight's `PreflightRefusal`, or
    /// its command line prints [`ImportRefusals::import_report`].
    Refused(ImportRefusals),
}

/// The values an import refuses, never none, with the whole report they were found in.
///
/// `Display` and `Debug` hold no username and no address. The operator's report
/// ([`RefusedCheck::report`]) lists each refusal's problem and fix in words, usernames escaped,
/// never an address.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{} legacy account values cannot be imported", .report.refused.len())]
pub struct ImportRefusals {
    report: ImportReport,
}

impl ImportRefusals {
    /// `report` refuses at least one value.
    pub(super) const fn new(report: ImportReport) -> Self {
        Self { report }
    }

    /// The whole report, for the operator's tool: every refused value, and every account without
    /// a confirmed address.
    #[must_use]
    pub const fn import_report(&self) -> &ImportReport {
        &self.report
    }
}

impl RefusedCheck for ImportRefusals {
    fn report(&self) -> RefusalReport {
        RefusalReport::new(self.to_string()).list("  ", &self.report.refused)
    }
}

/// What [`super::AccountImport::check`] found in the legacy table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportReport {
    /// The legacy rows read.
    pub accounts: u64,
    /// Every refused value, by account id, then field. The import runs only when this is empty.
    pub refused: Vec<ImportRefusal>,
    /// Every account without a confirmed address, by id.
    pub unverified: Vec<UnverifiedAccount>,
}

impl ImportReport {
    /// Whether the import would run: what [`AccountImportCheck`] tells a product.
    pub(super) fn is_importable(&self) -> bool {
        self.refused.is_empty()
    }
}
