//! The one entry point for checking a local password.
//!
//! Every path that accepts a local password (web login, protocol endpoints
//! such as Yggdrasil `authenticate`, `WebDAV` Basic auth, linking an external
//! identity by password) calls [`CredentialVerifier::verify`]. Its shape makes
//! the safe order the only order:
//!
//! 1. The submitted identifier is parsed into a [`LoginIdentifier`]. An empty,
//!    oversized or unparsable identifier is rejected at once: no account can
//!    match it, and whether an input parses depends only on public rules, never
//!    on stored accounts, so answering it fast reveals nothing.
//! 2. The [`LoginBackoff`] bucket of the canonical identifier and source is
//!    checked, and again after the hash. A refused attempt does no lookup and
//!    no hash (or never learns the hash's result) and is not recorded.
//! 3. The product's lookup runs, and the password is verified against the
//!    account's hash, or against a dummy hash (made with the same policy) when
//!    there is no account, no local password or an unusable stored hash, on
//!    one queued permit, so every account-dependent path costs one hash.
//! 4. Only an accepted password hands the account back
//!    ([`CredentialOutcome::Accepted`]); the product checks account state
//!    (disabled, unactivated, MFA) afterwards, so state is never observable
//!    without the password. Every rejection is the same opaque
//!    [`CredentialRejection`], whose reason is for audit and metrics only.
//! 5. A rejection of a parsed identifier records a backoff failure, an
//!    acceptance a success, before the product's state checks.
//!
//! Accepted residual risk: a stored hash made with older, cheaper (or
//! costlier) Argon2 parameters is verified with those parameters, so its
//! response time differs from the dummy's, which uses the current policy. An
//! attacker timing many attempts can tell such an account exists. Rehashing on
//! login ([`VerifiedCredential::needs_rehash`]) shrinks the set over time;
//! burning a second, current-policy hash for legacy accounts would double their
//! cost and still differ under load, so it is not done.

use std::future::Future;
use std::net::IpAddr;
use std::sync::Arc;

use aster_forge_validation::login::LoginIdentifier;
use aster_forge_validation::username::UsernamePolicy;

use crate::password::StoredHashCheck;
use crate::{
    LoginBackoff, LoginBackoffDecision, LoginBackoffKey, PasswordHashRuntime, PasswordWorkError,
};

/// Default longest identifier accepted, in bytes.
pub const DEFAULT_MAX_IDENTIFIER_BYTES: usize = 512;
/// Default longest password accepted, in bytes. Longer passwords are
/// rejected without hashing, so request bodies cannot buy unbounded hash work.
pub const DEFAULT_MAX_PASSWORD_BYTES: usize = 1024;

/// An account as the verifier sees it: the login value it was found by and
/// its local password hash.
pub trait CredentialAccount: Send {
    /// The account's stored login value the lookup matched (its username or
    /// email column, as stored). The verifier compares it byte for byte with
    /// the identifier's canonical key and treats a mismatch as an unknown
    /// account, so a lookup whose collation matches more spellings (for
    /// example accent- or case-insensitive) can never reach an account under
    /// a backoff bucket other than its own.
    fn login_key(&self) -> &str;

    /// The stored password hash, or `None` for an account without a local
    /// password (external sign-in only), which verifies like an unknown one.
    fn password_hash(&self) -> Option<&str>;
}

/// One submitted credential.
#[derive(Clone, Copy)]
pub struct CredentialAttempt<'a> {
    /// The identifier as submitted (username or email); the verifier hands it
    /// to the product's normalizer.
    pub identifier: &'a str,
    /// The password as submitted.
    pub password: &'a str,
    /// The client address, resolved through the same trusted-proxy rules as
    /// the IP rate limiter (`aster_forge_middleware::client_ip`).
    pub source: IpAddr,
}

impl std::fmt::Debug for CredentialAttempt<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CredentialAttempt(..)")
    }
}

/// Input size limits of a [`CredentialVerifier`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CredentialLimits {
    max_identifier_bytes: usize,
    max_password_bytes: usize,
}

impl CredentialLimits {
    /// Limits for identifiers and passwords, in bytes.
    ///
    /// # Errors
    ///
    /// Returns [`crate::AuthError::InvalidPolicy`] when a limit is zero.
    pub const fn new(
        max_identifier_bytes: usize,
        max_password_bytes: usize,
    ) -> crate::Result<Self> {
        if max_identifier_bytes == 0 || max_password_bytes == 0 {
            return Err(crate::AuthError::InvalidPolicy);
        }
        Ok(Self {
            max_identifier_bytes,
            max_password_bytes,
        })
    }

    /// Longest identifier accepted, in bytes.
    #[must_use]
    pub const fn max_identifier_bytes(&self) -> usize {
        self.max_identifier_bytes
    }

    /// Longest password accepted, in bytes.
    #[must_use]
    pub const fn max_password_bytes(&self) -> usize {
        self.max_password_bytes
    }
}

impl Default for CredentialLimits {
    fn default() -> Self {
        Self {
            max_identifier_bytes: DEFAULT_MAX_IDENTIFIER_BYTES,
            max_password_bytes: DEFAULT_MAX_PASSWORD_BYTES,
        }
    }
}

/// Result of [`CredentialVerifier::verify`].
#[derive(Debug)]
#[must_use]
pub enum CredentialOutcome<A> {
    /// The password matched; the account is the product's to check further.
    Accepted(VerifiedCredential<A>),
    /// The attempt was rejected. Map every rejection to one client response.
    Rejected(CredentialRejection),
    /// The identifier and source are backing off; nothing was looked up,
    /// hashed or recorded. The only distinguishable outcome (429), and it does
    /// not reveal whether the identifier exists: unknown identifiers back off
    /// the same way.
    Backoff {
        /// Whole seconds until the next attempt is admitted, for `Retry-After`.
        retry_after_seconds: u64,
    },
}

/// An account whose password matched. `Debug` hides the account and the login identifier: the
/// product's account type may print its login and password hash.
pub struct VerifiedCredential<A> {
    account: A,
    identifier: LoginIdentifier,
    needs_rehash: bool,
}

impl<A> std::fmt::Debug for VerifiedCredential<A> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VerifiedCredential")
            .field("account", &"<redacted>")
            .field("identifier", &"<redacted>")
            .field("needs_rehash", &self.needs_rehash)
            .finish()
    }
}

impl<A> VerifiedCredential<A> {
    /// The account the product looked up.
    #[must_use]
    pub const fn account(&self) -> &A {
        &self.account
    }

    /// The account, owned.
    #[must_use]
    pub fn into_account(self) -> A {
        self.account
    }

    /// The parsed identifier the account was looked up by.
    #[must_use]
    pub const fn identifier(&self) -> &LoginIdentifier {
        &self.identifier
    }

    /// Whether the stored hash uses an outdated work factor. Rehash only after
    /// the product's state checks admitted the login, so a rejected account's
    /// right password costs the same as a wrong one.
    #[must_use]
    pub const fn needs_rehash(&self) -> bool {
        self.needs_rehash
    }
}

/// A rejected credential. Opaque on purpose: it carries no client-facing
/// distinction; [`reason`](Self::reason) is for audit logs and metrics only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CredentialRejection {
    reason: CredentialRejectionReason,
}

impl CredentialRejection {
    /// Why the attempt was rejected, for audit and metrics. Never put it in a
    /// response: that turns the verifier into an account-existence oracle.
    #[must_use]
    pub const fn reason(&self) -> CredentialRejectionReason {
        self.reason
    }
}

/// Audit-only reason of a [`CredentialRejection`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CredentialRejectionReason {
    /// The identifier or password was empty or over its limit.
    InvalidInput,
    /// The identifier is neither an email address nor a username under the
    /// verifier's policy.
    MalformedIdentifier,
    /// No account has this identifier.
    UnknownAccount,
    /// The account has no local password.
    NoLocalPassword,
    /// The password did not match.
    WrongPassword,
    /// The account's stored hash cannot be verified (corrupt, empty, a
    /// legacy format such as bcrypt, or over the verification limits). Logged
    /// as a warning; the attempt cost one dummy hash on the same permit and
    /// counts toward the backoff like any other rejection.
    UnusableStoredHash,
}

impl CredentialRejectionReason {
    /// Stable snake-case label for metrics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidInput => "invalid_input",
            Self::MalformedIdentifier => "malformed_identifier",
            Self::UnknownAccount => "unknown_account",
            Self::NoLocalPassword => "no_local_password",
            Self::WrongPassword => "wrong_password",
            Self::UnusableStoredHash => "unusable_stored_hash",
        }
    }
}

/// Infrastructure failures of [`CredentialVerifier::verify`]. Nothing is
/// recorded in the backoff when one occurs. Each variant displays fixed text;
/// driver and library messages stay in [`source`](std::error::Error::source)
/// for logs and never reach `Display`.
#[derive(Debug, thiserror::Error)]
pub enum CredentialError<E> {
    /// The product's lookup failed; its error is carried unchanged as the
    /// source. `Display` is this fixed text and never includes it.
    #[error("credential lookup failed")]
    Lookup(#[source] E),
    /// Password verification could not run (the hash worker is closed or
    /// failed). An unusable stored hash is a rejection, not this error.
    #[error("credential verification failed")]
    PasswordWork(#[source] PasswordWorkError),
}

impl<E> CredentialError<E> {
    /// The variant as a static `snake_case` name, for the DEBUG event.
    const fn kind_str(&self) -> &'static str {
        match self {
            Self::Lookup(_) => "lookup",
            Self::PasswordWork(_) => "password_work",
        }
    }
}

/// Verifies local passwords in the one safe order. Construct one per process
/// with [`new`](Self::new) and share clones.
#[derive(Clone)]
pub struct CredentialVerifier {
    hasher: PasswordHashRuntime,
    backoff: LoginBackoff,
    dummy_hash: Arc<str>,
    limits: CredentialLimits,
    usernames: UsernamePolicy,
}

impl std::fmt::Debug for CredentialVerifier {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CredentialVerifier")
            .field("backoff", &self.backoff)
            .field("limits", &self.limits)
            .field("usernames", &self.usernames)
            .finish_non_exhaustive()
    }
}

impl CredentialVerifier {
    /// A verifier over the product's password-hash runtime, login backoff
    /// (use [`LoginBackoff::disabled`] when rate limiting is off) and username
    /// policy: the product's one policy, the same it registers and derives
    /// usernames with; identifiers without `@` are parsed with it.
    ///
    /// Hashes a random secret with the runtime's policy once, as the dummy
    /// that unknown identifiers are verified against, so their cost matches
    /// accounts hashed with the current policy.
    ///
    /// # Errors
    ///
    /// Returns the [`PasswordWorkError`] when the dummy cannot be hashed.
    pub async fn new(
        hasher: PasswordHashRuntime,
        backoff: LoginBackoff,
        usernames: UsernamePolicy,
    ) -> Result<Self, PasswordWorkError> {
        let dummy_hash = hasher
            .hash_password(&uuid::Uuid::new_v4().to_string())
            .await?;
        Ok(Self {
            hasher,
            backoff,
            dummy_hash: Arc::from(dummy_hash),
            limits: CredentialLimits::default(),
            usernames,
        })
    }

    /// The username policy in use.
    #[must_use]
    pub const fn username_policy(&self) -> &UsernamePolicy {
        &self.usernames
    }

    /// Replaces the input limits.
    #[must_use]
    pub const fn with_limits(mut self, limits: CredentialLimits) -> Self {
        self.limits = limits;
        self
    }

    /// The login backoff in use, for paths that share its buckets.
    #[must_use]
    pub const fn backoff(&self) -> &LoginBackoff {
        &self.backoff
    }

    /// Checks one credential.
    ///
    /// The submitted identifier is parsed into a [`LoginIdentifier`] (an
    /// email address when it contains `@`, otherwise a username under
    /// [`username_policy`](Self::username_policy)); the backoff bucket and the
    /// lookup both use its canonical key, so case variants share one bucket.
    /// `lookup` finds the account by that identifier (by its canonical key,
    /// compared byte-exactly); it runs only after the backoff admitted the
    /// attempt, and its result reaches the caller only inside
    /// [`CredentialOutcome::Accepted`].
    ///
    /// Work per outcome, so response time does not reveal whether an account
    /// exists:
    ///
    /// - an empty, oversized or unparsable identifier does no backoff check,
    ///   no lookup and no hash, and records nothing (it has no bucket; its
    ///   outcome depends only on public parsing rules);
    /// - a backed-off attempt does nothing;
    /// - an empty or oversized password does no lookup and no hash and
    ///   records one failure;
    /// - every other attempt (unknown account, account without a local
    ///   password, unusable stored hash, wrong or right password) queues for
    ///   exactly one hash permit and records one failure, or a success when
    ///   accepted.
    ///
    /// The backoff is checked again after the hash: an attempt of a
    /// concurrent burst whose bucket entered backoff while it waited for the
    /// hash budget gets [`CredentialOutcome::Backoff`], never its result, and
    /// is not recorded.
    ///
    /// Cancelling the future before the verification finishes records
    /// nothing; the blocking hash still runs to completion on its permit.
    /// Cancelling it while it records behaves like the backoff's own
    /// `record_failure` / `record_success` (a failure may count without its
    /// deadline; a success reset may be partial).
    ///
    /// # Errors
    ///
    /// [`CredentialError::Lookup`] carries the lookup's error as its source;
    /// [`CredentialError::PasswordWork`] reports that the hash worker is
    /// closed or failed. An unusable stored hash (corrupt, legacy, over the
    /// verification limits) is not an error: it is a counted
    /// [`CredentialRejectionReason::UnusableStoredHash`] rejection. Neither
    /// error records anything.
    ///
    /// Each outcome is logged at DEBUG (`outcome`, the rejection `reason`,
    /// `needs_rehash`, `retry_after_ms`), never the identifier, the password or
    /// the source.
    pub async fn verify<A, E, L, F>(
        &self,
        attempt: CredentialAttempt<'_>,
        lookup: L,
    ) -> Result<CredentialOutcome<A>, CredentialError<E>>
    where
        A: CredentialAccount,
        L: FnOnce(&LoginIdentifier) -> F,
        F: Future<Output = Result<Option<A>, E>>,
    {
        let result = self.verify_attempt(attempt, lookup).await;
        match &result {
            Ok(CredentialOutcome::Accepted(credential)) => aster_forge_logging::debug!(
                outcome = "accepted",
                needs_rehash = credential.needs_rehash,
                "credential verified"
            ),
            Ok(CredentialOutcome::Rejected(rejection)) => aster_forge_logging::debug!(
                outcome = "rejected",
                reason = rejection.reason.as_str(),
                "credential verified"
            ),
            Ok(CredentialOutcome::Backoff {
                retry_after_seconds,
            }) => aster_forge_logging::debug!(
                outcome = "backoff",
                retry_after_ms = retry_after_seconds.saturating_mul(1000),
                "credential verified"
            ),
            Err(error) => aster_forge_logging::debug!(
                outcome = "error",
                error_kind = error.kind_str(),
                "credential verified"
            ),
        }
        result
    }

    async fn verify_attempt<A, E, L, F>(
        &self,
        attempt: CredentialAttempt<'_>,
        lookup: L,
    ) -> Result<CredentialOutcome<A>, CredentialError<E>>
    where
        A: CredentialAccount,
        L: FnOnce(&LoginIdentifier) -> F,
        F: Future<Output = Result<Option<A>, E>>,
    {
        let identifier_ok = !attempt.identifier.is_empty()
            && attempt.identifier.len() <= self.limits.max_identifier_bytes;
        if !identifier_ok {
            return Ok(rejection(CredentialRejectionReason::InvalidInput));
        }
        let Some(identifier) = LoginIdentifier::parse(attempt.identifier, &self.usernames)
            .ok()
            .filter(|identifier| identifier.canonical().len() <= self.limits.max_identifier_bytes)
        else {
            return Ok(rejection(CredentialRejectionReason::MalformedIdentifier));
        };
        let key = LoginBackoffKey::new(&identifier, attempt.source);

        if let LoginBackoffDecision::Backoff {
            retry_after_seconds,
        } = self.backoff.check(&key).await
        {
            return Ok(CredentialOutcome::Backoff {
                retry_after_seconds,
            });
        }

        if attempt.password.is_empty() || attempt.password.len() > self.limits.max_password_bytes {
            return Ok(self
                .reject(&key, CredentialRejectionReason::InvalidInput)
                .await);
        }

        // Only an account stored under exactly this canonical key is this
        // identifier's account.
        let account = lookup(&identifier)
            .await
            .map_err(CredentialError::Lookup)?
            .filter(|account| account.login_key() == identifier.canonical());
        let check = self
            .hasher
            .verify_stored_or_dummy(
                attempt.password,
                account.as_ref().and_then(CredentialAccount::password_hash),
                &self.dummy_hash,
            )
            .await
            .map_err(CredentialError::PasswordWork)?;
        if let Some(backoff) = self.backoff_after_hash(&key).await {
            return Ok(backoff);
        }
        let reason = match (account, check) {
            (None, _) => CredentialRejectionReason::UnknownAccount,
            (Some(_), StoredHashCheck::Dummy) => CredentialRejectionReason::NoLocalPassword,
            (Some(_), StoredHashCheck::UnusableStored) => {
                aster_forge_logging::warn!(
                    "stored password hash cannot be verified; rejecting the attempt"
                );
                CredentialRejectionReason::UnusableStoredHash
            }
            (Some(_), StoredHashCheck::Stored(verification)) if !verification.is_valid => {
                CredentialRejectionReason::WrongPassword
            }
            (Some(account), StoredHashCheck::Stored(verification)) => {
                self.backoff.record_success(&key).await;
                return Ok(CredentialOutcome::Accepted(VerifiedCredential {
                    account,
                    identifier,
                    needs_rehash: verification.needs_rehash,
                }));
            }
        };
        Ok(self.reject(&key, reason).await)
    }

    /// Attempts that passed the first check together (a concurrent burst)
    /// queue for the hash budget; once earlier ones pushed the bucket into
    /// backoff, later ones must neither learn their result nor be counted.
    async fn backoff_after_hash<A>(&self, key: &LoginBackoffKey) -> Option<CredentialOutcome<A>> {
        match self.backoff.check(key).await {
            LoginBackoffDecision::Backoff {
                retry_after_seconds,
            } => Some(CredentialOutcome::Backoff {
                retry_after_seconds,
            }),
            LoginBackoffDecision::Allowed => None,
        }
    }

    async fn reject<A>(
        &self,
        key: &LoginBackoffKey,
        reason: CredentialRejectionReason,
    ) -> CredentialOutcome<A> {
        let _ = self.backoff.record_failure(key).await;
        rejection(reason)
    }
}

/// A rejection that records nothing.
const fn rejection<A>(reason: CredentialRejectionReason) -> CredentialOutcome<A> {
    CredentialOutcome::Rejected(CredentialRejection { reason })
}

#[cfg(test)]
mod event_tests;
#[cfg(test)]
mod tests;
