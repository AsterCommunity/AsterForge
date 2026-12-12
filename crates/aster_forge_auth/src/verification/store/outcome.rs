//! What the token store hands back: issued links and codes, a found link, a link plan, a
//! consumed record, a pending token and a code's verdict.

use chrono::{DateTime, Utc};
use zeroize::Zeroizing;

use super::super::secret::{IssueId, LinkSecret};
use super::super::subject::{VerificationPurpose, VerificationSubject, VerificationTarget};

/// What kind of token a pending verification is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum VerificationKind {
    /// A link carrying a [`LinkSecret`].
    Link,
    /// A short code.
    Code,
}

/// A link to mail: the secret, the issue's fence and its expiry, and whether it is a live link
/// mailed again ([`VerificationTokenStore::mail_link_in`](super::VerificationTokenStore::mail_link_in)). `Debug` hides the secret.
#[derive(Debug)]
pub struct IssuedLink {
    pub(super) secret: LinkSecret,
    pub(super) issue_id: IssueId,
    pub(super) expires_at: DateTime<Utc>,
    pub(super) repeat: bool,
}

impl IssuedLink {
    /// The secret, for the link.
    #[must_use]
    pub const fn secret(&self) -> &LinkSecret {
        &self.secret
    }

    /// The issue's fence, for the mail's idempotency key.
    #[must_use]
    pub const fn issue_id(&self) -> &IssueId {
        &self.issue_id
    }

    /// When the link stops verifying. Mailing a link again never moves it later; a shorter
    /// lifetime or an earlier cap moves it earlier.
    #[must_use]
    pub const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }

    /// Whether this is the live link mailed again (`true`) or a new issue (`false`).
    #[must_use]
    pub const fn is_repeat(&self) -> bool {
        self.repeat
    }
}

/// An issued code: the digits to send (shown once), the issue's fence and its expiry. `Debug`
/// hides the code, and it is zeroed on drop.
pub struct IssuedCode {
    pub(super) code: Zeroizing<String>,
    pub(super) issue_id: IssueId,
    pub(super) expires_at: DateTime<Utc>,
}

impl IssuedCode {
    /// The code's digits.
    #[must_use]
    pub fn code(&self) -> &str {
        &self.code
    }

    /// The issue's fence, for the mail's idempotency key.
    #[must_use]
    pub const fn issue_id(&self) -> &IssueId {
        &self.issue_id
    }

    /// When the code stops verifying.
    #[must_use]
    pub const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }
}

impl std::fmt::Debug for IssuedCode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IssuedCode")
            .field("issue_id", &self.issue_id)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// A live link [`VerificationTokenStore::find_link`](super::VerificationTokenStore::find_link) found, read without a lock: its
/// [`subject`](Self::subject) tells the product which account (or flow) to lock before
/// [`VerificationTokenStore::consume_link_in`](super::VerificationTokenStore::consume_link_in). It fences the issue it found: after a re-issue it
/// consumes nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundLink {
    pub(super) purpose: VerificationPurpose,
    pub(super) subject: VerificationSubject,
    pub(super) target: Option<VerificationTarget>,
    pub(super) issue_id: IssueId,
}

impl FoundLink {
    /// The link's purpose.
    #[must_use]
    pub const fn purpose(&self) -> &VerificationPurpose {
        &self.purpose
    }

    /// Whom the link is for.
    #[must_use]
    pub const fn subject(&self) -> &VerificationSubject {
        &self.subject
    }

    /// What the link carries, as issued: compare it with the account under its lock (an address
    /// changed since the issue refuses the link). It cannot change without a new issue, which
    /// [`VerificationTokenStore::consume_link_in`](super::VerificationTokenStore::consume_link_in)
    /// fences off.
    #[must_use]
    pub const fn target(&self) -> Option<&VerificationTarget> {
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
pub struct LinkPlan {
    pub(super) purpose: VerificationPurpose,
    pub(super) subject: VerificationSubject,
    pub(super) target: Option<VerificationTarget>,
    pub(super) repeat: bool,
}

impl LinkPlan {
    /// Whether the live link would be mailed again (a repeat for the allowance); otherwise a new
    /// one would be issued. The mail decides on the locked row ([`IssuedLink::is_repeat`]).
    #[must_use]
    pub const fn is_repeat(&self) -> bool {
        self.repeat
    }
}

/// A token consumed by its confirmation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerificationRecord {
    pub(super) purpose: VerificationPurpose,
    pub(super) subject: VerificationSubject,
    pub(super) target: Option<VerificationTarget>,
    pub(super) issue_id: IssueId,
    pub(super) issued_at: DateTime<Utc>,
    pub(super) expires_at: DateTime<Utc>,
}

impl VerificationRecord {
    /// The token's purpose.
    #[must_use]
    pub const fn purpose(&self) -> &VerificationPurpose {
        &self.purpose
    }

    /// Whom the token was for.
    #[must_use]
    pub const fn subject(&self) -> &VerificationSubject {
        &self.subject
    }

    /// What the token carried.
    #[must_use]
    pub const fn target(&self) -> Option<&VerificationTarget> {
        self.target.as_ref()
    }

    /// The consumed issue's fence, for the idempotency key of what the confirmation sends.
    #[must_use]
    pub const fn issue_id(&self) -> &IssueId {
        &self.issue_id
    }

    /// When the store issued it.
    #[must_use]
    pub const fn issued_at(&self) -> DateTime<Utc> {
        self.issued_at
    }

    /// When it would have expired.
    #[must_use]
    pub const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }
}

/// A live token of one purpose and subject, without its secret, for a page saying "a code was
/// sent".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingVerification {
    pub(super) kind: VerificationKind,
    pub(super) target: Option<VerificationTarget>,
    pub(super) issue_id: IssueId,
    pub(super) issued_at: DateTime<Utc>,
    pub(super) expires_at: DateTime<Utc>,
    pub(super) attempts_left: u8,
}

impl PendingVerification {
    /// Link or code.
    #[must_use]
    pub const fn kind(&self) -> VerificationKind {
        self.kind
    }

    /// What the token carries.
    #[must_use]
    pub const fn target(&self) -> Option<&VerificationTarget> {
        self.target.as_ref()
    }

    /// The issue's fence.
    #[must_use]
    pub const fn issue_id(&self) -> &IssueId {
        &self.issue_id
    }

    /// When the store issued it.
    #[must_use]
    pub const fn issued_at(&self) -> DateTime<Utc> {
        self.issued_at
    }

    /// When it stops verifying.
    #[must_use]
    pub const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }

    /// Attempts left (1 for a link).
    #[must_use]
    pub const fn attempts_left(&self) -> u8 {
        self.attempts_left
    }
}

/// The answer to a code.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub enum CodeVerdict {
    /// The code was right and is now spent.
    Accepted(VerificationRecord),
    /// Malformed, wrong, expired, used, superseded, exhausted, or for another purpose or
    /// subject: one answer for all. A wrong or malformed code spent one attempt of a live code,
    /// which holds only if the caller **commits** after this answer; a rollback restores it.
    Rejected,
}

impl CodeVerdict {
    /// A stable `snake_case` name for logs and metrics labels.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Accepted(_) => "accepted",
            Self::Rejected => "rejected",
        }
    }
}
