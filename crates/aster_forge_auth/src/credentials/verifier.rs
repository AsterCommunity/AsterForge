//! The one entry point for checking a local password.

use std::future::Future;
use std::net::IpAddr;
use std::sync::Arc;

use aster_forge_validation::identity::login::LoginIdentifier;
use aster_forge_validation::identity::password::PasswordPolicy;
#[cfg(feature = "flows")]
use aster_forge_validation::identity::password::PasswordRejected;
use aster_forge_validation::identity::username::UsernamePolicy;

use super::password::StoredHashCheck;
#[cfg(doc)]
use crate::credentials::ExactIdentifier;
#[cfg(feature = "accounts")]
use crate::credentials::PasswordHash;
use crate::credentials::{
    CredentialIdentifier, InputBytes, LoginBackoff, LoginBackoffDecision, LoginBackoffKey,
    PasswordHashRuntime, PasswordWorkError,
};

/// Default longest identifier accepted: 512 bytes.
pub const DEFAULT_MAX_IDENTIFIER_BYTES: InputBytes = InputBytes::new::<512>();
/// Default longest password accepted: 1024 bytes. Longer passwords are rejected without hashing,
/// so request bodies cannot buy unbounded hash work.
pub const DEFAULT_MAX_PASSWORD_BYTES: InputBytes = InputBytes::new::<1024>();

/// How a [`CredentialVerifier`] parses submitted identifiers: the one
/// identifier kind of its login surface, under the product's rules.
///
/// A [`UsernamePolicy`] parses [`LoginIdentifier`]s (an email address when the
/// input contains `@`, otherwise a username under the policy). For an
/// [`ExactIdentifier`] namespace the product writes the parser, so its
/// stricter rules run inside the verifier and an input they refuse is a
/// [`CredentialRejectionReason::MalformedIdentifier`] like any other:
///
/// ```
/// use aster_forge_auth::credentials::{CredentialIdentifier, ExactIdentifier, IdentifierParser};
/// use aster_forge_utils::reverse_dns::ReverseDns;
///
/// const WEBDAV_ACCOUNTS: ReverseDns = ReverseDns::new("com.example.drive.webdav");
///
/// /// `WebDAV` account names: 1–64 bytes of visible ASCII (`0x21..=0x7e`, no space)
/// /// without `:` (RFC 7617), exact.
/// #[derive(Debug, Clone, Copy)]
/// struct WebdavAccounts;
///
/// impl IdentifierParser for WebdavAccounts {
///     type Identifier = ExactIdentifier;
///
///     fn parse_identifier(&self, submitted: &str) -> Option<ExactIdentifier> {
///         let visible = submitted
///             .bytes()
///             .all(|byte| (0x21..=0x7e).contains(&byte) && byte != b':');
///         if !(1..=64).contains(&submitted.len()) || !visible {
///             return None;
///         }
///         ExactIdentifier::new(WEBDAV_ACCOUNTS, submitted).ok()
///     }
/// }
///
/// let parsed = WebdavAccounts.parse_identifier("My.Dav@host").unwrap();
/// assert_eq!(parsed.login_key(), "My.Dav@host");
/// assert!(WebdavAccounts.parse_identifier("my:dav").is_none());
/// assert!(WebdavAccounts.parse_identifier("my dav").is_none());
/// assert!(WebdavAccounts.parse_identifier(&"d".repeat(65)).is_none());
/// ```
pub trait IdentifierParser: Send + Sync {
    /// The identifier kind this parser produces.
    type Identifier: CredentialIdentifier;

    /// The identifier `submitted` names, or `None` when it is not one. Must
    /// depend only on the input and public rules, never on stored accounts:
    /// a refusal is answered at once, with no backoff bucket, lookup or hash.
    fn parse_identifier(&self, submitted: &str) -> Option<Self::Identifier>;
}

impl IdentifierParser for UsernamePolicy {
    type Identifier = LoginIdentifier;

    fn parse_identifier(&self, submitted: &str) -> Option<LoginIdentifier> {
        LoginIdentifier::parse(submitted, self).ok()
    }
}

/// An account as the verifier sees it: the login value it was found by and
/// its local password hash.
pub trait CredentialAccount: Send {
    /// The account's stored login value the lookup matched (its username,
    /// email or account-name column, as stored). The verifier compares it byte
    /// for byte with the identifier's
    /// [`login_key`](CredentialIdentifier::login_key) and treats a mismatch as
    /// an unknown account, so a lookup whose collation matches more spellings (for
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
    /// The identifier as submitted; the verifier parses it with its
    /// [`IdentifierParser`].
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
    max_identifier_bytes: InputBytes,
    max_password_bytes: InputBytes,
}

impl CredentialLimits {
    /// Limits for identifiers and passwords.
    #[must_use]
    pub const fn new(max_identifier_bytes: InputBytes, max_password_bytes: InputBytes) -> Self {
        Self {
            max_identifier_bytes,
            max_password_bytes,
        }
    }

    /// Longest identifier accepted.
    #[must_use]
    pub const fn max_identifier_bytes(&self) -> InputBytes {
        self.max_identifier_bytes
    }

    /// Longest password accepted.
    #[must_use]
    pub const fn max_password_bytes(&self) -> InputBytes {
        self.max_password_bytes
    }

    /// Whether `text` is within `limit`. A limit is at most 64 KiB, so it fits `usize`.
    fn within(text: &str, limit: InputBytes) -> bool {
        text.len() <= limit.get::<usize>()
    }
}

impl Default for CredentialLimits {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_IDENTIFIER_BYTES, DEFAULT_MAX_PASSWORD_BYTES)
    }
}

/// Result of [`CredentialVerifier::verify`].
#[derive(Debug)]
#[must_use]
pub enum CredentialOutcome<A, I> {
    /// The password matched; the account is the product's to check further.
    Accepted(VerifiedCredential<A, I>),
    /// The attempt was rejected. Map every rejection to one client response.
    Rejected(CredentialRejection),
    /// The identifier and source are backing off, or the identifier's attempt
    /// bucket is empty; nothing was looked up, hashed or recorded. The only
    /// distinguishable outcome (429), and it does not reveal whether the
    /// identifier exists: unknown identifiers back off and empty their bucket
    /// the same way.
    Backoff {
        /// Whole seconds until the next attempt is admitted, for `Retry-After`.
        retry_after_seconds: u64,
    },
}

/// An account whose password matched. `Debug` hides the account and the login identifier: the
/// product's account type may print its login and password hash.
pub struct VerifiedCredential<A, I> {
    account: A,
    identifier: I,
    needs_rehash: bool,
}

impl<A, I> std::fmt::Debug for VerifiedCredential<A, I> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VerifiedCredential")
            .field("account", &"<redacted>")
            .field("identifier", &"<redacted>")
            .field("needs_rehash", &self.needs_rehash)
            .finish()
    }
}

impl<A, I> VerifiedCredential<A, I> {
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
    pub const fn identifier(&self) -> &I {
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
    /// The verifier's [`IdentifierParser`] refused the identifier (for a
    /// [`UsernamePolicy`]: neither an email address nor a username under it).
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
/// and login surface with [`new`](Self::new) and share clones.
///
/// `P` is the surface's [`IdentifierParser`]: a [`UsernamePolicy`] for
/// username-or-email logins, the product's parser for exact account names
/// (for example `WebDAV` accounts). A product with both kinds builds one
/// verifier per kind; they may share one [`LoginBackoff`], since
/// identifiers of different kinds or namespaces never share a bucket.
///
/// Every path that accepts a local password (web login, protocol endpoints
/// such as Yggdrasil `authenticate`, `WebDAV` Basic auth, linking an external
/// identity by password) calls [`CredentialVerifier::verify`], on the verifier
/// of its identifier kind. Its shape makes
/// the safe order the only order:
///
/// 1. The submitted identifier is parsed by the verifier's [`IdentifierParser`]:
///    into a [`LoginIdentifier`] (a username or an email address) by a
///    [`UsernamePolicy`], or into an [`ExactIdentifier`] (an account name in a
///    product namespace, such as a `WebDAV` account) by the product's parser. An
///    empty, oversized or unparsable identifier is rejected at once: no account
///    can match it, and whether an input parses depends only on public rules,
///    never on stored accounts, so answering it fast reveals nothing.
/// 2. The [`LoginBackoff`] bucket of the parsed identifier and source is
///    checked, and again after the hash; an attempt it admits then takes one
///    attempt from the identifier's attempt bucket, shared by every source
///    (the policy's [`AttemptBucket`](crate::credentials::AttemptBucket), see
///    [`LoginBackoff`]).
///    A refused attempt does no lookup and no hash (or never learns the
///    hash's result) and is not recorded.
/// 3. The product's lookup runs, and the password is verified against the
///    account's hash, or against a dummy hash (made with the same policy) when
///    there is no account, no local password or an unusable stored hash, on
///    one queued permit, so every account-dependent path costs one hash.
/// 4. Only an accepted password hands the account back
///    ([`CredentialOutcome::Accepted`]); the product checks account state
///    (disabled, unactivated, MFA) afterwards, so state is never observable
///    without the password. Every rejection is the same opaque
///    [`CredentialRejection`], whose reason is for audit and metrics only.
/// 5. A rejection of a parsed identifier records a backoff failure, an
///    acceptance a success, before the product's state checks.
///
/// Accepted residual risk: a stored hash made with older, cheaper (or
/// costlier) Argon2 parameters is verified with those parameters, so its
/// response time differs from the dummy's, which uses the current policy. An
/// attacker timing many attempts can tell such an account exists. Rehashing on
/// login ([`VerifiedCredential::needs_rehash`]) shrinks the set over time;
/// burning a second, current-policy hash for legacy accounts would double their
/// cost and still differ under load, so it is not done.
#[derive(Clone)]
pub struct CredentialVerifier<P> {
    hasher: PasswordHashRuntime,
    backoff: LoginBackoff,
    dummy_hash: Arc<str>,
    limits: CredentialLimits,
    password_policy: PasswordPolicy,
    identifiers: P,
}

impl<P: std::fmt::Debug> std::fmt::Debug for CredentialVerifier<P> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CredentialVerifier")
            .field("backoff", &self.backoff)
            .field("limits", &self.limits)
            .field("identifiers", &self.identifiers)
            .finish_non_exhaustive()
    }
}

/// A new password's hash that the verifier made after checking the password against its
/// [`PasswordPolicy`] and the password limit a sign-in checks
/// (`CredentialVerifier::hash_new_password`, feature `flows`): the only kind of hash an
/// account's password is set to (a registration, an administrator's new account or temporary
/// password, a reset, a change, an invitation), so no path sets a password the policy refuses or
/// its sign-in would refuse unhashed. `Debug` hides it. Outside the crate only the verifier makes
/// one (and, for tests, `accounts::test_support::new_password_hash`); inside it, only the
/// verifier and test code build one from its field. The account lifecycle names it (`accounts`).
#[cfg(feature = "accounts")]
pub struct NewPasswordHash(pub(crate) PasswordHash);

#[cfg(feature = "accounts")]
impl NewPasswordHash {
    pub(crate) const fn hash(&self) -> &PasswordHash {
        &self.0
    }
}

#[cfg(feature = "accounts")]
impl std::fmt::Debug for NewPasswordHash {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("NewPasswordHash(..)")
    }
}

/// Why [`CredentialVerifier::hash_new_password`] made no hash.
#[cfg(feature = "flows")]
#[derive(Debug, thiserror::Error)]
pub enum NewPasswordError {
    /// The password is outside the verifier's [`PasswordPolicy`] (or longer than the password
    /// limit a sign-in checks). Nothing was hashed. Map it to one stable client code.
    #[error("the new password was rejected")]
    Rejected(#[source] PasswordRejected),
    /// The hash workers are closed or failed.
    #[error("the new password could not be hashed")]
    Work(#[source] PasswordWorkError),
}

#[cfg(feature = "flows")]
impl<P> CredentialVerifier<P> {
    /// Checks a new password against the verifier's [`PasswordPolicy`] and hashes it, as given,
    /// with the verifier's runtime, outside any lock. The NFC form is only counted, never hashed:
    /// the account then signs in with exactly what was typed. The one way to set an account's
    /// password: a registration, an administrator's new account or temporary password
    /// (`AdminChange::TemporaryPassword`), a reset, a change and an invitation all take its
    /// result, so none of them can skip the policy.
    ///
    /// # Errors
    ///
    /// [`NewPasswordError::Rejected`] when the policy refuses it, or when it is longer than the
    /// password limit a sign-in checks (possible only for input far from NFC); nothing is hashed.
    /// [`NewPasswordError::Work`] when the hash workers are closed or failed.
    pub async fn hash_new_password(
        &self,
        password: &str,
    ) -> Result<NewPasswordHash, NewPasswordError> {
        self.password_policy
            .check(password)
            .map_err(NewPasswordError::Rejected)?;
        if !CredentialLimits::within(password, self.limits.max_password_bytes) {
            return Err(NewPasswordError::Rejected(self.password_policy.rejected()));
        }
        self.hasher
            .hash_password(password)
            .await
            .map(NewPasswordHash)
            .map_err(NewPasswordError::Work)
    }
}

impl<P: IdentifierParser> CredentialVerifier<P> {
    /// A verifier over the product's password-hash runtime, login backoff
    /// (use [`LoginBackoff::disabled`] when rate limiting is off) and
    /// identifier parser. For a [`UsernamePolicy`] that is the product's one
    /// policy, the same it registers and derives usernames with.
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
        identifiers: P,
    ) -> Result<Self, PasswordWorkError> {
        let dummy_hash = hasher
            .hash_password(&uuid::Uuid::new_v4().to_string())
            .await?;
        Ok(Self {
            hasher,
            backoff,
            dummy_hash: Arc::from(dummy_hash.as_str()),
            limits: CredentialLimits::default(),
            password_policy: PasswordPolicy::default(),
            identifiers,
        })
    }

    /// The identifier parser in use.
    #[must_use]
    pub const fn identifier_parser(&self) -> &P {
        &self.identifiers
    }

    /// The rule every new password meets: `hash_new_password` (feature `flows`) enforces it.
    /// Products use it to check a password early (a request validator) and for passwords of their
    /// own tables (a `WebDAV` account's), so their answer is the same one.
    #[must_use]
    pub const fn password_policy(&self) -> &PasswordPolicy {
        &self.password_policy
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
    /// The submitted identifier is parsed by the
    /// [`identifier_parser`](Self::identifier_parser); the backoff bucket and
    /// the lookup both use the parsed identifier, so the spellings a
    /// [`LoginIdentifier`] canonicalizes share one bucket, and an
    /// [`ExactIdentifier`] is bucketed and matched exactly as submitted.
    /// `lookup` finds the account by that identifier (by its
    /// [`login_key`](CredentialIdentifier::login_key), compared byte-exactly);
    /// it runs only after the backoff admitted the attempt, and its result
    /// reaches the caller only inside [`CredentialOutcome::Accepted`].
    ///
    /// Work per outcome, so response time does not reveal whether an account
    /// exists:
    ///
    /// - an empty, oversized or unparsable identifier does no backoff check,
    ///   no lookup and no hash, and records nothing (it has no bucket; its
    ///   outcome depends only on public parsing rules);
    /// - a backed-off attempt does nothing;
    /// - every other attempt takes one attempt from the identifier's attempt
    ///   bucket first, and an empty bucket answers
    ///   [`CredentialOutcome::Backoff`] with nothing else done;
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
    ) -> Result<CredentialOutcome<A, P::Identifier>, CredentialError<E>>
    where
        A: CredentialAccount,
        L: FnOnce(&P::Identifier) -> F,
        F: Future<Output = Result<Option<A>, E>>,
    {
        let mut throttle = Throttle::SourceBackoff;
        let result = self.verify_attempt(attempt, lookup, &mut throttle).await;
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
                cause = throttle.as_str(),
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

    /// The attempt in its safe order; a [`CredentialOutcome::Backoff`] from the attempt bucket
    /// sets `throttle`, which otherwise stays the source's backoff.
    async fn verify_attempt<A, E, L, F>(
        &self,
        attempt: CredentialAttempt<'_>,
        lookup: L,
        throttle: &mut Throttle,
    ) -> Result<CredentialOutcome<A, P::Identifier>, CredentialError<E>>
    where
        A: CredentialAccount,
        L: FnOnce(&P::Identifier) -> F,
        F: Future<Output = Result<Option<A>, E>>,
    {
        let identifier_ok = !attempt.identifier.is_empty()
            && CredentialLimits::within(attempt.identifier, self.limits.max_identifier_bytes);
        if !identifier_ok {
            return Ok(rejection(CredentialRejectionReason::InvalidInput));
        }
        // The parsed key is bounded too: a `LoginIdentifier`'s canonical form can be longer
        // than its input (a punycode domain is kept in Unicode, which can take more bytes). An
        // exact identifier's key is its input, so this never refuses one the input check
        // admitted.
        let Some(identifier) = self
            .identifiers
            .parse_identifier(attempt.identifier)
            .filter(|identifier| {
                CredentialLimits::within(identifier.login_key(), self.limits.max_identifier_bytes)
            })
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
        if let Some(retry_after_seconds) = self.backoff.take_account_attempt(&identifier).await {
            *throttle = Throttle::AttemptBucket;
            return Ok(CredentialOutcome::Backoff {
                retry_after_seconds,
            });
        }

        if attempt.password.is_empty()
            || !CredentialLimits::within(attempt.password, self.limits.max_password_bytes)
        {
            return Ok(self
                .reject(&key, CredentialRejectionReason::InvalidInput)
                .await);
        }

        // Only an account stored under exactly this key is this identifier's
        // account.
        let account = lookup(&identifier)
            .await
            .map_err(CredentialError::Lookup)?
            .filter(|account| account.login_key() == identifier.login_key());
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
            (Some(_), StoredHashCheck::Stored(verification)) if !verification.is_valid() => {
                CredentialRejectionReason::WrongPassword
            }
            (Some(account), StoredHashCheck::Stored(verification)) => {
                self.backoff.record_success(&key).await;
                return Ok(CredentialOutcome::Accepted(VerifiedCredential {
                    account,
                    identifier,
                    needs_rehash: verification.needs_rehash(),
                }));
            }
        };
        Ok(self.reject(&key, reason).await)
    }

    /// Attempts that passed the first check together (a concurrent burst)
    /// queue for the hash budget; once earlier ones pushed the bucket into
    /// backoff, later ones must neither learn their result nor be counted.
    async fn backoff_after_hash<A>(
        &self,
        key: &LoginBackoffKey,
    ) -> Option<CredentialOutcome<A, P::Identifier>> {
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
    ) -> CredentialOutcome<A, P::Identifier> {
        let _ = self.backoff.record_failure(key).await;
        rejection(reason)
    }
}

/// Which limit answered a [`CredentialOutcome::Backoff`], for the DEBUG event's `cause`.
#[derive(Clone, Copy)]
enum Throttle {
    /// The identifier-and-source backoff.
    SourceBackoff,
    /// The identifier's attempt bucket, shared by every source.
    AttemptBucket,
}

impl Throttle {
    const fn as_str(self) -> &'static str {
        match self {
            Self::SourceBackoff => "source_backoff",
            Self::AttemptBucket => "attempt_bucket",
        }
    }
}

/// A rejection that records nothing.
const fn rejection<A, I>(reason: CredentialRejectionReason) -> CredentialOutcome<A, I> {
    CredentialOutcome::Rejected(CredentialRejection { reason })
}

#[cfg(test)]
mod event_tests;
#[cfg(test)]
mod tests;
