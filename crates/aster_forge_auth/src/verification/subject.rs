//! What a token is for ([`VerificationPurpose`]), whom it is for ([`VerificationSubject`]) and
//! what it carries ([`VerificationTarget`]).

use aster_forge_db::schema::ReverseDns;

use super::error::{Result, VerificationField, VerificationFieldProblem, invalid};
use crate::shared::AccountId;
use crate::shared::AuthTxn;
use crate::shared::stage::AccountHeld;

/// Longest encoded subject, in bytes (the column width).
pub const MAX_SUBJECT_BYTES: usize = 191;

/// Longest target value or binding, in bytes (the longest email address, RFC 3696 errata).
pub const MAX_TARGET_BYTES: usize = 320;

const ACCOUNT_PREFIX: &str = "account:";
const FLOW_PREFIX: &str = "flow:";

/// What a token proves, chosen by the product as a reverse-DNS name (for example
/// `com.astercosm.drive.password-reset`). Tokens of one purpose never verify for another.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct VerificationPurpose(ReverseDns);

impl VerificationPurpose {
    /// The purpose named `name`.
    #[must_use]
    pub const fn new(name: ReverseDns) -> Self {
        Self(name)
    }

    /// The name, as stored.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

/// Whom a token is for: one live token per purpose and subject, so issuing again supersedes.
///
/// | Constructor | Stored |
/// |---|---|
/// | [`Self::account_of`] for account 42 | `account:42` |
/// | [`Self::flow`] | `flow:<64 lowercase hex>` |
/// | [`Self::product_flow`]`(com.astercosm.drive.mfa-login, 7)` | `com.astercosm.drive.mfa-login#7` |
///
/// An account subject comes only from a transaction that holds the account's lock, and the
/// store methods refuse it in a transaction holding another account or none
/// ([`super::VerificationStoreError::AccountNotHeld`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct VerificationSubject(String);

impl VerificationSubject {
    /// The account whose row `txn` holds locked.
    ///
    /// # Errors
    ///
    /// [`super::VerificationStoreError::InvalidEntry`] for an account id of zero or below.
    pub fn account_of<S>(txn: &AuthTxn<'_, S, AccountHeld>) -> Result<Self> {
        let account = txn.account();
        if account.get() <= 0 {
            return Err(invalid(
                VerificationField::Account,
                VerificationFieldProblem::NotPositive,
            ));
        }
        Ok(Self(Self::encoded_account(account)))
    }

    /// The stored form of `account`'s subject.
    pub(super) fn encoded_account(account: AccountId) -> String {
        format!("{ACCOUNT_PREFIX}{account}")
    }

    /// A Forge flow (an external sign-in's pending flow), by the SHA-256 digest of its token.
    #[must_use]
    pub fn flow(digest: &[u8; 32]) -> Self {
        let mut subject = String::with_capacity(FLOW_PREFIX.len() + 64);
        subject.push_str(FLOW_PREFIX);
        subject.push_str(&aster_forge_crypto::bytes_to_hex(digest));
        Self(subject)
    }

    /// A row `id` of the product's own flow table named `kind` (for example a login flow
    /// waiting for its email code).
    ///
    /// # Errors
    ///
    /// [`super::VerificationStoreError::InvalidEntry`] for an id of zero or below.
    pub fn product_flow(kind: &ReverseDns, id: i64) -> Result<Self> {
        if id <= 0 {
            return Err(invalid(
                VerificationField::ProductFlowId,
                VerificationFieldProblem::NotPositive,
            ));
        }
        let subject = format!("{}#{id}", kind.as_str());
        // A 128-byte name and the longest id make 148 bytes; the check keeps the column's
        // bound explicit.
        if subject.len() > MAX_SUBJECT_BYTES {
            return Err(invalid(
                VerificationField::Subject,
                VerificationFieldProblem::TooLong {
                    max_bytes: MAX_SUBJECT_BYTES,
                },
            ));
        }
        Ok(Self(subject))
    }

    /// The encoded subject, as stored.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The account of an account subject; `None` for flow subjects.
    #[must_use]
    pub fn account(&self) -> Option<AccountId> {
        self.0
            .strip_prefix(ACCOUNT_PREFIX)
            .and_then(|id| id.parse().ok())
            .map(AccountId::new)
    }

    /// A subject read back from the table, which only the constructors above wrote.
    pub(super) const fn stored(subject: String) -> Self {
        Self(subject)
    }
}

/// What a token carries to its confirmation: a value (the new email address of an email
/// change, say) and optionally a binding the issuer re-checks then (the address the change
/// started from). Each is 1 to [`MAX_TARGET_BYTES`] bytes without NUL. `Debug` shows lengths
/// only.
#[derive(Clone, PartialEq, Eq)]
pub struct VerificationTarget {
    value: String,
    binding: Option<String>,
}

fn check_text(field: VerificationField, text: &str) -> Result<()> {
    let problem = if text.is_empty() {
        Some(VerificationFieldProblem::Empty)
    } else if text.len() > MAX_TARGET_BYTES {
        Some(VerificationFieldProblem::TooLong {
            max_bytes: MAX_TARGET_BYTES,
        })
    } else if text.contains('\0') {
        Some(VerificationFieldProblem::ContainsNul)
    } else {
        None
    };
    problem.map_or(Ok(()), |problem| Err(invalid(field, problem)))
}

impl VerificationTarget {
    /// A target carrying `value`.
    ///
    /// # Errors
    ///
    /// [`super::VerificationStoreError::InvalidEntry`] for an empty value, one over
    /// [`MAX_TARGET_BYTES`] or one with NUL.
    pub fn new(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        check_text(VerificationField::Target, &value)?;
        Ok(Self {
            value,
            binding: None,
        })
    }

    /// The same target, also carrying `binding`.
    ///
    /// # Errors
    ///
    /// As [`Self::new`], for the binding.
    pub fn with_binding(self, binding: impl Into<String>) -> Result<Self> {
        let binding = binding.into();
        check_text(VerificationField::Binding, &binding)?;
        Ok(Self {
            binding: Some(binding),
            ..self
        })
    }

    /// The value.
    #[must_use]
    pub fn value(&self) -> &str {
        &self.value
    }

    /// The binding, if the issuer set one.
    #[must_use]
    pub fn binding(&self) -> Option<&str> {
        self.binding.as_deref()
    }

    /// A target read back from the table, which only [`Self::new`] and [`Self::with_binding`]
    /// wrote.
    pub(super) fn stored(value: Option<String>, binding: Option<String>) -> Option<Self> {
        value.map(|value| Self { value, binding })
    }
}

impl std::fmt::Debug for VerificationTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VerificationTarget")
            .field("value_bytes", &self.value.len())
            .field("binding_bytes", &self.binding.as_ref().map(String::len))
            .finish()
    }
}
