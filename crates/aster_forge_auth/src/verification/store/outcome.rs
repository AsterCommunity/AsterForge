//! What the token store hands back: issued links and codes, a found link, a link plan, a
//! consumed record and a code's verdict.

use chrono::{DateTime, Utc};
#[cfg(feature = "mfa")]
use zeroize::Zeroizing;

use super::super::secret::{IssueId, LinkSecret};
use super::super::subject::{VerificationPurpose, VerificationSubject, VerificationTarget};

/// Whether a mail is a new one or the live link mailed again: what the allowance takes and the
/// delivery logs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mailing {
    /// A new link (or a notice, which is never mailed again).
    New,
    /// The live link mailed again: same secret and issue, an expiry never later.
    Again,
}

/// A link to mail: the secret and its expiry, and whether it is a new link or the live one
/// mailed again ([`VerificationTokenStore::mail_link_in`](super::VerificationTokenStore::mail_link_in)). `Debug` hides the secret.
#[derive(Debug)]
pub(crate) struct IssuedLink {
    pub(super) secret: LinkSecret,
    pub(super) expires_at: DateTime<Utc>,
    pub(super) mailing: Mailing,
}

impl IssuedLink {
    /// The secret, for the link.
    #[must_use]
    pub(crate) const fn secret(&self) -> &LinkSecret {
        &self.secret
    }

    /// When the link stops verifying. Mailing a link again never moves it later; a shorter
    /// lifetime or an earlier cap moves it earlier.
    #[must_use]
    pub(crate) const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }

    /// A new issue, or the live link mailed again.
    #[must_use]
    pub(crate) const fn mailing(&self) -> Mailing {
        self.mailing
    }
}

/// An issued code (feature `mfa`): the digits to send (shown once) and its expiry. `Debug` hides
/// the code, and it is zeroed on drop.
#[cfg(feature = "mfa")]
pub(crate) struct IssuedCode {
    pub(super) code: Zeroizing<String>,
    pub(super) expires_at: DateTime<Utc>,
}

#[cfg(feature = "mfa")]
impl IssuedCode {
    /// The code's digits.
    #[must_use]
    pub(crate) fn code(&self) -> &str {
        &self.code
    }

    /// When the code stops verifying.
    #[must_use]
    pub(crate) const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }
}

#[cfg(feature = "mfa")]
impl std::fmt::Debug for IssuedCode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IssuedCode")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// A live link [`VerificationTokenStore::find_link`](super::VerificationTokenStore::find_link) found, read without a lock: its
/// [`subject`](Self::subject) tells the product which account (or flow) to lock before
/// [`VerificationTokenStore::consume_link_in`](super::VerificationTokenStore::consume_link_in). It fences the issue it found: after a re-issue it
/// consumes nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FoundLink {
    pub(super) purpose: VerificationPurpose,
    pub(super) subject: VerificationSubject,
    pub(super) target: Option<VerificationTarget>,
    pub(super) issue_id: IssueId,
}

impl FoundLink {
    /// Whom the link is for.
    #[must_use]
    pub(crate) const fn subject(&self) -> &VerificationSubject {
        &self.subject
    }

    /// What the link carries, as issued: compare it with the account under its lock (an address
    /// changed since the issue refuses the link). It cannot change without a new issue, which
    /// [`VerificationTokenStore::consume_link_in`](super::VerificationTokenStore::consume_link_in)
    /// fences off.
    #[must_use]
    pub(crate) const fn target(&self) -> Option<&VerificationTarget> {
        self.target.as_ref()
    }
}

/// What [`VerificationTokenStore::plan_link_in`](super::VerificationTokenStore::plan_link_in)
/// read before the product's mail allowance: whether the live link would be mailed again, and
/// the purpose, subject and target that
/// [`VerificationTokenStore::mail_link_in`](super::VerificationTokenStore::mail_link_in) then
/// mails for, judging again on the locked row.
#[derive(Debug)]
#[must_use]
pub(crate) struct LinkPlan {
    pub(super) purpose: VerificationPurpose,
    pub(super) subject: VerificationSubject,
    pub(super) target: Option<VerificationTarget>,
    pub(super) mailing: Mailing,
}

impl LinkPlan {
    /// Whether the live link would be mailed again (a repeat for the allowance) or a new one
    /// issued. The mail decides on the locked row ([`IssuedLink::mailing`]).
    #[must_use]
    pub(crate) const fn mailing(&self) -> Mailing {
        self.mailing
    }
}

/// A token consumed by its confirmation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VerificationRecord {
    pub(super) purpose: VerificationPurpose,
    pub(super) subject: VerificationSubject,
    pub(super) target: Option<VerificationTarget>,
    pub(super) issue_id: IssueId,
    pub(super) issued_at: DateTime<Utc>,
    pub(super) expires_at: DateTime<Utc>,
}

#[cfg(feature = "mfa")]
impl VerificationRecord {
    /// What the token carried: the second-factor step checks a code was mailed for its sign-in.
    #[must_use]
    pub(crate) const fn target(&self) -> Option<&VerificationTarget> {
        self.target.as_ref()
    }
}

/// The answer to a code (feature `mfa`).
#[cfg(feature = "mfa")]
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub(crate) enum CodeVerdict {
    /// The code was right and is now spent.
    Accepted(VerificationRecord),
    /// Malformed, wrong, expired, used, superseded, exhausted, or for another purpose or
    /// subject: one answer for all. A wrong or malformed code spent one attempt of a live code,
    /// which holds only if the caller **commits** after this answer; a rollback restores it.
    Rejected,
}

#[cfg(feature = "mfa")]
impl CodeVerdict {
    /// A stable `snake_case` name for logs and metrics labels.
    #[must_use]
    pub(crate) const fn as_str(&self) -> &'static str {
        match self {
            Self::Accepted(_) => "accepted",
            Self::Rejected => "rejected",
        }
    }
}
