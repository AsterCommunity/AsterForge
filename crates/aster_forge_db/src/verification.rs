//! One-time verification tokens and request cooldowns.
//!
//! Account activation, password reset, contact (email) change, login email
//! codes and external-auth email verification all hand a one-time secret to
//! the owner of an address and later exchange it for an action. This module is
//! the single implementation of the properties that make those secrets safe:
//!
//! - **Hash-only storage.** The raw secret is returned once by `issue_*` and
//!   never stored; the table keeps its SHA-256.
//! - **Purpose and owner binding.** Every token belongs to one
//!   [`VerificationPurpose`] and one [`VerificationSubject`] (an account id, a
//!   flow id). A secret issued for one purpose never verifies for another, and
//!   a code verifies only for its own subject.
//! - **The target lives only in the record.** The address or value the token
//!   confirms ([`VerificationTarget`], e.g. a new email address) is stored
//!   server side and returned on consumption. No API accepts a target from the
//!   caller at consumption time, so a link cannot be pointed somewhere else.
//! - **Single use, atomically.** Consumption is one fenced conditional
//!   `UPDATE`; of any number of concurrent consumers exactly one wins.
//! - **Expiry.** A token is live while `now < expires_at`.
//! - **Supersession.** There is at most one token per (purpose, subject):
//!   issuing a new one replaces the previous one in the same statement, so an
//!   older link or code stops working the moment a new one exists.
//! - **Uniform rejection.** Wrong purpose, wrong subject, unknown, expired,
//!   consumed, superseded and exhausted tokens all yield `None`; the caller
//!   cannot (and its clients therefore cannot) tell them apart.
//!
//! It also owns the one cooldown primitive for these flows,
//! [`VerificationStore::try_start_cooldown`], keyed by (purpose, subject) where
//! the subject is an account id or a normalized recipient address, so a
//! cooldown works without an account row. The decision is internal: flow code
//! turns a [`CooldownDecision::CoolingDown`] into the uniform response for
//! anonymous flows and into a structured `429` with `Retry-After` only for an
//! authenticated caller acting on its own account.
//!
//! # Transactions
//!
//! Every operation takes the connection to run on, so it can join the
//! product's transaction: issue the token and enqueue its mail together,
//! consume the token and apply the account change together. Rolling the
//! transaction back undoes the issue, the consumption or the cooldown start.
//! Two consequences products must respect:
//!
//! - A rejected [`consume_code`](VerificationStore::consume_code) spends one of
//!   the code's attempts. Commit the transaction after a rejection (or call it
//!   outside one); rolling it back refunds the attempt and turns the attempt
//!   limit into no limit.
//! - Lock order: when the product also locks the owner's row, lock it
//!   **before** issuing or consuming, in every flow, so issuance and
//!   confirmation take the two locks in the same order. Use
//!   [`find_link`](VerificationStore::find_link) to learn the owner of a link
//!   before locking it, then [`consume_link`](VerificationStore::consume_link),
//!   which re-checks everything atomically.
//!
//! # Storage
//!
//! Two Forge-owned tables, created by
//! `aster_forge_db_migration::forge_migrations()`:
//! `aster_forge_verification_tokens` (one row per purpose and subject) and
//! `aster_forge_verification_cooldowns` (one row per purpose and subject digest; the
//! subject itself, often an address of someone without an account, is stored
//! only as its SHA-256). Both are bounded by the number of distinct subjects;
//! [`VerificationStore::delete_expired`] removes rows that no longer matter and
//! belongs in a periodic cleanup task.
//!
//! Products use these tables only through [`VerificationStore`] (or the
//! account-flow kernels built on it): they never build rows, query them or
//! run SQL against them. The table names and builders exist for
//! `aster_forge_db_migration` only.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{
    Alias, ColumnDef, Expr, ExprTrait as _, Index, IndexCreateStatement, OnConflict, Table,
    TableCreateStatement,
};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, EntityTrait, QueryFilter, Set, Statement,
};

use crate::DbError;
use crate::lock::LockingSelect;

/// Verification token table name.
#[doc(hidden)]
pub const VERIFICATION_TOKENS_TABLE: &str = "aster_forge_verification_tokens";
/// Verification cooldown table name.
#[doc(hidden)]
pub const VERIFICATION_COOLDOWNS_TABLE: &str = "aster_forge_verification_cooldowns";
/// Index on `aster_forge_verification_tokens.token_hash`, used by link lookups.
#[doc(hidden)]
pub const VERIFICATION_TOKENS_HASH_INDEX: &str = "idx_aster_forge_verification_tokens_token_hash";
/// Index on `aster_forge_verification_tokens.expires_at`, used by cleanup.
#[doc(hidden)]
pub const VERIFICATION_TOKENS_EXPIRES_AT_INDEX: &str =
    "idx_aster_forge_verification_tokens_expires_at";
/// Index on `aster_forge_verification_cooldowns.available_at`, used by cleanup.
#[doc(hidden)]
pub const VERIFICATION_COOLDOWNS_AVAILABLE_AT_INDEX: &str =
    "idx_aster_forge_verification_cooldowns_available_at";

/// Name of the Forge migration that creates `aster_forge_verification_tokens`.
pub const FORGE_VERIFICATION_TOKENS_MIGRATION: &str = "forge_m20261202_000300_verification_tokens";
/// Name of the Forge migration that creates `aster_forge_verification_cooldowns`.
pub const FORGE_VERIFICATION_COOLDOWNS_MIGRATION: &str =
    "forge_m20261202_000301_verification_cooldowns";

/// Longest purpose name, in bytes.
pub const MAX_VERIFICATION_PURPOSE_LEN: usize = 64;
/// Longest subject, in bytes.
pub const MAX_VERIFICATION_SUBJECT_LEN: usize = 191;
/// Longest target, in bytes.
pub const MAX_VERIFICATION_TARGET_LEN: usize = 512;
/// Longest lifetime of a token or cooldown (30 days).
pub const MAX_VERIFICATION_DURATION: Duration = Duration::from_hours(30 * 24);
/// Fewest digits a verification code may have.
pub const MIN_VERIFICATION_CODE_DIGITS: u8 = 6;
/// Most digits a verification code may have.
pub const MAX_VERIFICATION_CODE_DIGITS: u8 = 10;
/// Most attempts a verification code may allow.
pub const MAX_VERIFICATION_CODE_ATTEMPTS: u8 = 20;

/// Columns the store reads and writes, checked by `verify_schema`.
const TOKEN_COLUMNS: &[&str] = &[
    "purpose",
    "subject",
    "kind",
    "token_hash",
    "target",
    "binding",
    "attempts_left",
    "issue_id",
    "issued_at",
    "expires_at",
    "consumed_at",
];
const COOLDOWN_COLUMNS: &[&str] = &["purpose", "subject_digest", "available_at", "holder"];

/// Random bytes in a link secret (256 bits).
const LINK_SECRET_BYTES: usize = 32;
/// Characters of a link secret: 32 bytes in URL-safe base64 without padding.
const LINK_SECRET_LEN: usize = 43;

/// The stored `kind` of a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Link,
    Code,
}

impl TokenKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Link => "link",
            Self::Code => "code",
        }
    }
}

/// 128 random bits identifying one token issue: consumption is fenced on it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct IssueId(String);

impl IssueId {
    fn random() -> Self {
        Self(random_hex_128())
    }
}

/// What a token or cooldown is for, such as `password_reset`.
///
/// A product-chosen, stable name: it is stored, so renaming a purpose
/// invalidates its outstanding tokens and cooldowns. 1 to
/// [`MAX_VERIFICATION_PURPOSE_LEN`] bytes of `a-z`, `0-9`, `_`, `.`, `:` and
/// `-`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct VerificationPurpose(&'static str);

impl VerificationPurpose {
    /// A purpose from a literal name. Declare purposes as constants:
    ///
    /// ```
    /// use aster_forge_db::verification::VerificationPurpose;
    /// const PASSWORD_RESET: VerificationPurpose = VerificationPurpose::new("password_reset");
    /// ```
    ///
    /// An invalid name in a `const` fails compilation:
    ///
    /// ```compile_fail
    /// use aster_forge_db::verification::VerificationPurpose;
    /// const BAD: VerificationPurpose = VerificationPurpose::new("Password Reset");
    /// ```
    ///
    /// # Panics
    ///
    /// Panics when `name` is empty, longer than
    /// [`MAX_VERIFICATION_PURPOSE_LEN`] or contains another character; in a
    /// `const` item that is a compile error.
    #[must_use]
    pub const fn new(name: &'static str) -> Self {
        assert!(
            is_valid_purpose(name.as_bytes()),
            "verification purpose must be 1-64 bytes of a-z, 0-9, '_', '.', ':' or '-'"
        );
        Self(name)
    }

    /// The stored name.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        self.0
    }
}

impl std::fmt::Debug for VerificationPurpose {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("VerificationPurpose")
            .field(&self.0)
            .finish()
    }
}

const fn is_valid_purpose(name: &[u8]) -> bool {
    if name.is_empty() || name.len() > MAX_VERIFICATION_PURPOSE_LEN {
        return false;
    }
    let mut index = 0;
    while index < name.len() {
        let byte = name[index];
        if !(byte.is_ascii_lowercase()
            || byte.is_ascii_digit()
            || matches!(byte, b'_' | b'.' | b':' | b'-'))
        {
            return false;
        }
        index += 1;
    }
    true
}

/// Who a token belongs to: an account id, a flow id, or another owner key the
/// product chooses. 1 to [`MAX_VERIFICATION_SUBJECT_LEN`] bytes without
/// control characters or surrounding whitespace, compared byte for byte on
/// every backend. Debug output hides the value.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct VerificationSubject(String);

impl VerificationSubject {
    /// Validates a subject.
    ///
    /// # Errors
    ///
    /// Returns [`VerificationError::InvalidSubject`] when the subject is empty,
    /// too long, starts or ends with whitespace or contains a control
    /// character.
    pub fn new(subject: impl Into<String>) -> Result<Self, VerificationError> {
        let subject = subject.into();
        if subject.is_empty()
            || subject.len() > MAX_VERIFICATION_SUBJECT_LEN
            || subject.trim() != subject
            || subject.chars().any(char::is_control)
        {
            return Err(VerificationError::InvalidSubject);
        }
        Ok(Self(subject))
    }

    /// The subject as stored.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for VerificationSubject {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("VerificationSubject(..)")
    }
}

/// What a token confirms, such as the new email address of a contact change.
/// Stored with the token and only ever read back from it. At most
/// [`MAX_VERIFICATION_TARGET_LEN`] bytes, no NUL. Debug output hides the
/// value.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct VerificationTarget {
    value: String,
    binding: Option<String>,
}

impl VerificationTarget {
    /// Validates a target.
    ///
    /// # Errors
    ///
    /// Returns [`VerificationError::InvalidTarget`] when the target is longer
    /// than [`MAX_VERIFICATION_TARGET_LEN`] bytes or contains a NUL character
    /// (which `PostgreSQL` text columns cannot store).
    pub fn new(target: impl Into<String>) -> Result<Self, VerificationError> {
        Ok(Self {
            value: checked_target(target.into())?,
            binding: None,
        })
    }

    /// Adds an issuer-side binding the consumer re-checks at confirmation,
    /// such as the account's confirmed address when an email change was
    /// requested: if it no longer matches, the token must be refused. Stored
    /// with the token, never sent in it.
    ///
    /// # Errors
    ///
    /// As [`new`](Self::new), for the binding.
    pub fn with_binding(mut self, binding: impl Into<String>) -> Result<Self, VerificationError> {
        self.binding = Some(checked_target(binding.into())?);
        Ok(self)
    }

    /// The target as stored.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.value
    }

    /// The issuer-side binding, if any.
    #[must_use]
    pub fn binding(&self) -> Option<&str> {
        self.binding.as_deref()
    }

    /// The target as an owned string.
    #[must_use]
    pub fn into_inner(self) -> String {
        self.value
    }
}

fn checked_target(value: String) -> Result<String, VerificationError> {
    if value.len() > MAX_VERIFICATION_TARGET_LEN || value.contains('\0') {
        return Err(VerificationError::InvalidTarget);
    }
    Ok(value)
}

impl std::fmt::Debug for VerificationTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("VerificationTarget(..)")
    }
}

/// How long a token lives or a cooldown runs: one second to
/// [`MAX_VERIFICATION_DURATION`] (30 days). Constructed once, at
/// configuration time, so no store call can be handed an out-of-range
/// duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Lifetime(Duration);

impl Lifetime {
    /// A lifetime of `duration`.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidLifetime`] below one second or above
    /// [`MAX_VERIFICATION_DURATION`].
    pub const fn new(duration: Duration) -> Result<Self, InvalidLifetime> {
        if duration.as_nanos() < Duration::from_secs(1).as_nanos()
            || duration.as_nanos() > MAX_VERIFICATION_DURATION.as_nanos()
        {
            return Err(InvalidLifetime);
        }
        Ok(Self(duration))
    }

    /// A lifetime of `seconds`, for constants and defaults.
    ///
    /// ```
    /// use aster_forge_db::verification::Lifetime;
    /// const RESET_TTL: Lifetime = Lifetime::from_secs(3600);
    /// ```
    ///
    /// An out-of-range literal in a `const` fails compilation:
    ///
    /// ```compile_fail
    /// use aster_forge_db::verification::Lifetime;
    /// const NEVER: Lifetime = Lifetime::from_secs(0);
    /// ```
    ///
    /// # Panics
    ///
    /// Panics when `seconds` is out of range; in a `const` item that is a
    /// compile error.
    #[must_use]
    pub const fn from_secs(seconds: u64) -> Self {
        assert!(
            seconds >= 1 && seconds <= MAX_VERIFICATION_DURATION.as_secs(),
            "verification lifetime must be 1 second to 30 days"
        );
        Self(Duration::from_secs(seconds))
    }

    /// The duration.
    #[must_use]
    pub const fn get(self) -> Duration {
        self.0
    }

    /// The shorter of `self` and the time left until `deadline`; `None` when
    /// less than one second is left. For a token that must not outlive the
    /// flow it completes.
    #[must_use]
    pub fn capped_at(self, deadline: DateTime<Utc>, now: DateTime<Utc>) -> Option<Self> {
        let remaining = (deadline - now).to_std().ok()?;
        Self::new(remaining.min(self.0)).ok()
    }

    /// `now` plus the lifetime, truncated to microseconds so the stored and
    /// the returned deadline agree on every backend.
    ///
    /// # Errors
    ///
    /// Returns [`VerificationError::InvalidPolicy`] when the sum is not a
    /// representable time.
    pub fn after(self, now: DateTime<Utc>) -> Result<DateTime<Utc>, VerificationError> {
        chrono::Duration::from_std(self.0)
            .ok()
            .and_then(|duration| now.checked_add_signed(duration))
            .map(truncate_to_micros)
            .ok_or(VerificationError::InvalidPolicy)
    }

    fn as_chrono(self) -> chrono::Duration {
        // At most 30 days, always representable.
        chrono::Duration::from_std(self.0).unwrap_or(chrono::Duration::MAX)
    }
}

/// A duration outside one second to 30 days.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("verification lifetime must be 1 second to 30 days")]
pub struct InvalidLifetime;

impl From<InvalidLifetime> for VerificationError {
    fn from(_: InvalidLifetime) -> Self {
        Self::InvalidPolicy
    }
}

/// The key a cooldown counts on: an account id, or a normalized recipient
/// address of someone who may have no account. Only its SHA-256 is stored.
/// Normalize addresses with `aster_forge_validation::email::normalize_email`
/// (the function the mail outbox keys recipients by), so one address is one
/// key. Debug output hides the value.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct CooldownKey {
    digest: String,
}

impl CooldownKey {
    /// The key for `subject` (an account id or a normalized address),
    /// hashed as given.
    #[must_use]
    pub fn new(subject: &str) -> Self {
        Self {
            digest: aster_forge_crypto::sha256_hex(subject.as_bytes()),
        }
    }
}

impl From<&VerificationSubject> for CooldownKey {
    fn from(subject: &VerificationSubject) -> Self {
        Self {
            digest: aster_forge_crypto::sha256_hex(subject.as_str().as_bytes()),
        }
    }
}

impl std::fmt::Debug for CooldownKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CooldownKey(..)")
    }
}

/// A link secret as submitted by a client, checked for the shape every
/// issued link has (43 URL-safe base64 characters) before any lookup.
/// Debug output hides it.
#[derive(Clone, PartialEq, Eq)]
pub struct LinkSecret {
    hash: String,
}

impl LinkSecret {
    /// Parses a submitted secret; `None` when it cannot be one Forge issued.
    #[must_use]
    pub fn parse(secret: &str) -> Option<Self> {
        let well_formed = secret.len() == LINK_SECRET_LEN
            && secret
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
        well_formed.then(|| Self {
            hash: link_hash(secret),
        })
    }
}

impl std::fmt::Debug for LinkSecret {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("LinkSecret(..)")
    }
}

/// A live link found by [`VerificationStore::find_link`]: the only input
/// [`VerificationStore::consume_link`] accepts, so a link is always looked up
/// (and its owner locked) before it is consumed. Consumption is fenced on
/// this very issue: a link re-issued in between is not consumed.
#[must_use = "a found link does nothing until it is consumed"]
pub struct FoundLink {
    purpose: VerificationPurpose,
    record: VerificationRecord,
    token_hash: String,
    issue_id: IssueId,
}

impl FoundLink {
    /// The token as stored. Advisory until consumed: only
    /// [`VerificationStore::consume_link`] decides.
    #[must_use]
    pub const fn record(&self) -> &VerificationRecord {
        &self.record
    }

    /// The owner the link was issued to.
    #[must_use]
    pub const fn subject(&self) -> &VerificationSubject {
        &self.record.subject
    }
}

impl std::fmt::Debug for FoundLink {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FoundLink")
            .field("purpose", &self.purpose)
            .field("record", &self.record)
            .finish_non_exhaustive()
    }
}

/// Shape, lifetime and attempt budget of verification codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerificationCodePolicy {
    digits: u8,
    max_attempts: u8,
    ttl: Lifetime,
}

impl VerificationCodePolicy {
    /// Codes of `digits` decimal digits, live for `ttl`, that allow
    /// `max_attempts` tries in total, the successful one included.
    ///
    /// # Errors
    ///
    /// Returns [`VerificationError::InvalidPolicy`] when `digits` is outside
    /// [`MIN_VERIFICATION_CODE_DIGITS`]..=[`MAX_VERIFICATION_CODE_DIGITS`] or
    /// `max_attempts` outside `1..=`[`MAX_VERIFICATION_CODE_ATTEMPTS`].
    pub fn new(digits: u8, max_attempts: u8, ttl: Lifetime) -> Result<Self, VerificationError> {
        if !(MIN_VERIFICATION_CODE_DIGITS..=MAX_VERIFICATION_CODE_DIGITS).contains(&digits)
            || !(1..=MAX_VERIFICATION_CODE_ATTEMPTS).contains(&max_attempts)
        {
            return Err(VerificationError::InvalidPolicy);
        }
        Ok(Self {
            digits,
            max_attempts,
            ttl,
        })
    }

    /// Decimal digits per code.
    #[must_use]
    pub const fn digits(&self) -> u8 {
        self.digits
    }

    /// Tries per code, the successful one included.
    #[must_use]
    pub const fn max_attempts(&self) -> u8 {
        self.max_attempts
    }

    /// How long a code stays live.
    #[must_use]
    pub const fn ttl(&self) -> Lifetime {
        self.ttl
    }
}

impl Default for VerificationCodePolicy {
    /// 8 digits, 5 attempts, 10 minutes.
    fn default() -> Self {
        Self {
            digits: 8,
            max_attempts: 5,
            ttl: Lifetime::from_secs(10 * 60),
        }
    }
}

/// A freshly issued secret: the only time the raw value exists.
///
/// Put [`secret`](Self::secret) into the mail (a link or a code) and drop it.
/// Debug output hides the secret.
#[must_use = "the secret exists only here; mail it or the token is useless"]
pub struct IssuedVerification {
    secret: String,
    expires_at: DateTime<Utc>,
}

impl IssuedVerification {
    /// The raw secret to deliver.
    #[must_use]
    pub fn secret(&self) -> &str {
        &self.secret
    }

    /// The raw secret, owned.
    #[must_use]
    pub fn into_secret(self) -> String {
        self.secret
    }

    /// When the token stops verifying.
    #[must_use]
    pub const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }
}

impl std::fmt::Debug for IssuedVerification {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IssuedVerification")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// A live token as stored, read by [`VerificationStore::find_link`] or
/// returned by a successful consumption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationRecord {
    /// Owner the token was issued to.
    pub subject: VerificationSubject,
    /// Target stored at issue time.
    pub target: Option<VerificationTarget>,
    /// When the token was issued.
    pub issued_at: DateTime<Utc>,
    /// When the token stops verifying.
    pub expires_at: DateTime<Utc>,
}

/// Outcome of [`VerificationStore::try_start_cooldown`]. Internal: flows map it
/// to their public response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum CooldownDecision {
    /// No cooldown was running; one has started now.
    Allowed,
    /// A cooldown is running.
    CoolingDown {
        /// Whole seconds until it ends, rounded up, at least 1.
        retry_after_seconds: u64,
    },
}

/// Errors of [`VerificationStore`]. Rejected tokens are not errors; they are
/// `None`.
#[derive(Debug, thiserror::Error)]
pub enum VerificationError {
    /// A subject was empty, too long or contained a control character.
    #[error("invalid verification subject")]
    InvalidSubject,
    /// A target was too long.
    #[error("invalid verification target")]
    InvalidTarget,
    /// A code policy was out of range, or `now` plus a [`Lifetime`] is not a
    /// representable time.
    #[error("invalid verification policy")]
    InvalidPolicy,
    /// The database lacks a Forge-owned verification table.
    #[error(
        "verification schema is missing {missing}; register \
         aster_forge_db_migration::forge_migrations() in the product Migrator and run \
         migration `{migration}`"
    )]
    SchemaOutdated {
        /// What is missing, such as ``table `aster_forge_verification_tokens` `` or
        /// ``column `aster_forge_verification_tokens.binding` ``.
        missing: String,
        /// Name of the Forge migration that provides it.
        migration: &'static str,
    },
    /// A [`CodeHashKey`] was shorter than [`MIN_CODE_HASH_KEY_BYTES`].
    #[error("verification code hash key must be at least 32 bytes")]
    InvalidCodeHashKey,
    /// A database operation failed.
    #[error(transparent)]
    Database(#[from] DbError),
}

impl From<sea_orm::DbErr> for VerificationError {
    fn from(error: sea_orm::DbErr) -> Self {
        Self::Database(DbError::from(error))
    }
}

impl VerificationError {
    /// Whether the error reports a missing Forge migration.
    #[must_use]
    pub const fn is_schema_outdated(&self) -> bool {
        matches!(self, Self::SchemaOutdated { .. })
    }
}

/// The verification token and cooldown store.
///
/// Use one store (and its clones) per database: the remembered schema check
/// is not keyed by connection, so a store already checked against one
/// database does not re-check another.
///
/// Stateless apart from remembering a successful schema check; construct one
/// at startup and share clones. The first operation (or
/// [`verify_schema`](Self::verify_schema)) checks that both tables exist and
/// fails with [`VerificationError::SchemaOutdated`] otherwise; a failed check
/// is repeated on the next operation.
#[derive(Clone)]
pub struct VerificationStore {
    schema_verified: Arc<AtomicBool>,
    code_key: CodeHashKey,
}

/// The secret verification codes are hashed with (HMAC-SHA-256). Codes are
/// short (6 to 10 digits): an unkeyed hash of one falls to enumeration from
/// a copy of the table, a keyed one does not without the key.
///
/// Derive it from the product's master key with [`derive`](Self::derive)
/// (the default: no extra secret to manage), or pass a separate secret of at
/// least 32 bytes kept outside the database to [`new`](Self::new). Changing
/// the key (rotating the master key included) invalidates outstanding codes
/// only, which live minutes. Links are 256-bit secrets and are not keyed.
/// `Debug` hides the key, and its memory is zeroed on drop.
#[derive(Clone)]
pub struct CodeHashKey(Arc<zeroize::Zeroizing<Vec<u8>>>);

/// Fewest bytes a [`CodeHashKey`] takes.
pub const MIN_CODE_HASH_KEY_BYTES: usize = 32;

/// The HKDF info label [`CodeHashKey::derive`] uses; versioned, so a change
/// of derivation is a new label.
pub const CODE_HASH_KEY_LABEL: &str = "aster-forge/verification-code-hash/v1";

impl CodeHashKey {
    /// The key derived from the product's master key: HKDF-SHA256 with the
    /// fixed label [`CODE_HASH_KEY_LABEL`]. Deterministic, so every instance
    /// of the product derives the same key.
    #[must_use]
    pub fn derive(master: &aster_forge_crypto::MasterKey) -> Self {
        Self::from_subkey(&master.derive_subkey(CODE_HASH_KEY_LABEL))
    }

    fn from_subkey(subkey: &[u8; 32]) -> Self {
        Self(Arc::new(zeroize::Zeroizing::new(subkey.to_vec())))
    }

    /// A key from `secret`.
    ///
    /// # Errors
    ///
    /// Returns [`VerificationError::InvalidCodeHashKey`] for fewer than
    /// [`MIN_CODE_HASH_KEY_BYTES`] bytes.
    pub fn new(secret: impl Into<Vec<u8>>) -> Result<Self, VerificationError> {
        let secret = zeroize::Zeroizing::new(secret.into());
        if secret.len() < MIN_CODE_HASH_KEY_BYTES {
            return Err(VerificationError::InvalidCodeHashKey);
        }
        Ok(Self(Arc::new(secret)))
    }
}

impl std::fmt::Debug for CodeHashKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CodeHashKey(..)")
    }
}

impl std::fmt::Debug for VerificationStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VerificationStore")
            .field(
                "schema_verified",
                &self.schema_verified.load(Ordering::Acquire),
            )
            .finish_non_exhaustive()
    }
}

impl VerificationStore {
    /// A store hashing codes with `code_key`, whose schema has not been
    /// checked yet.
    #[must_use]
    pub fn new(code_key: CodeHashKey) -> Self {
        Self {
            schema_verified: Arc::default(),
            code_key,
        }
    }

    /// Checks the schema now, for products that want to fail fast at startup.
    ///
    /// # Errors
    ///
    /// Returns [`VerificationError::SchemaOutdated`] naming the missing Forge
    /// migration, or [`VerificationError::Database`] when the catalog query
    /// fails.
    pub async fn verify_schema<C: ConnectionTrait>(&self, db: &C) -> Result<(), VerificationError> {
        if self.schema_verified.load(Ordering::Acquire) {
            return Ok(());
        }
        for (table, migration, columns, key) in [
            (
                VERIFICATION_TOKENS_TABLE,
                FORGE_VERIFICATION_TOKENS_MIGRATION,
                TOKEN_COLUMNS,
                &["purpose", "subject"][..],
            ),
            (
                VERIFICATION_COOLDOWNS_TABLE,
                FORGE_VERIFICATION_COOLDOWNS_MIGRATION,
                COOLDOWN_COLUMNS,
                &["purpose", "subject_digest"][..],
            ),
        ] {
            let missing = crate::schema_check::missing_columns(db, table, columns).await?;
            if missing.len() == columns.len() {
                return Err(VerificationError::SchemaOutdated {
                    missing: format!("table `{table}`"),
                    migration,
                });
            }
            if let Some(column) = missing.first() {
                return Err(VerificationError::SchemaOutdated {
                    missing: format!("column `{table}.{column}`"),
                    migration,
                });
            }
            if !crate::schema_check::has_primary_key(db, table, key).await? {
                return Err(VerificationError::SchemaOutdated {
                    missing: format!("primary key `{table}({})`", key.join(", ")),
                    migration,
                });
            }
        }
        self.schema_verified.store(true, Ordering::Release);
        Ok(())
    }

    /// Issues a link token: a 256-bit random secret (43 URL-safe base64
    /// characters) for `purpose` and `subject`, live for `ttl` from `now`.
    ///
    /// Replaces any earlier token of the same purpose and subject, consumed or
    /// not, in the same statement: there is never more than one, and the old
    /// secret stops verifying as soon as this statement takes effect. Of two
    /// concurrent issues, the one that writes last is the live token. The
    /// cooldown is a separate decision
    /// ([`try_start_cooldown`](Self::try_start_cooldown)), taken before.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn issue_link<C: ConnectionTrait>(
        &self,
        db: &C,
        purpose: VerificationPurpose,
        subject: &VerificationSubject,
        target: Option<&VerificationTarget>,
        ttl: Lifetime,
        now: DateTime<Utc>,
    ) -> Result<IssuedVerification, VerificationError> {
        let secret = random_link_secret();
        let token_hash = link_hash(&secret);
        self.write_token(
            db,
            TokenWrite {
                purpose,
                subject,
                target,
                ttl,
                now,
                kind: TokenKind::Link,
                token_hash,
                attempts_left: 1,
            },
        )
        .await
        .map(|expires_at| IssuedVerification { secret, expires_at })
    }

    /// Issues a numeric code for `purpose` and `subject`, live for the
    /// policy's TTL from `now`, verifiable [`VerificationCodePolicy::max_attempts`] times in
    /// total. Supersedes like [`issue_link`](Self::issue_link).
    ///
    /// Codes are short, so they are only ever checked against their own
    /// subject ([`consume_code`](Self::consume_code)) and their attempts are
    /// counted; they cannot be consumed as links.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn issue_code<C: ConnectionTrait>(
        &self,
        db: &C,
        purpose: VerificationPurpose,
        subject: &VerificationSubject,
        target: Option<&VerificationTarget>,
        policy: VerificationCodePolicy,
        now: DateTime<Utc>,
    ) -> Result<IssuedVerification, VerificationError> {
        let code = random_code(policy.digits);
        let token_hash = self.code_hash(purpose, subject, &code)?;
        self.write_token(
            db,
            TokenWrite {
                purpose,
                subject,
                target,
                ttl: policy.ttl,
                now,
                kind: TokenKind::Code,
                token_hash,
                attempts_left: i32::from(policy.max_attempts),
            },
        )
        .await
        .map(|expires_at| IssuedVerification {
            secret: code,
            expires_at,
        })
    }

    async fn write_token<C: ConnectionTrait>(
        &self,
        db: &C,
        write: TokenWrite<'_>,
    ) -> Result<DateTime<Utc>, VerificationError> {
        self.verify_schema(db).await?;
        let now = truncate_to_micros(write.now);
        let expires_at = write.ttl.after(now)?;
        let model = token::ActiveModel {
            purpose: Set(write.purpose.as_str().to_string()),
            subject: Set(write.subject.as_str().to_string()),
            kind: Set(write.kind.as_str().to_string()),
            token_hash: Set(write.token_hash),
            target: Set(write.target.map(|target| target.as_str().to_string())),
            binding: Set(write
                .target
                .and_then(VerificationTarget::binding)
                .map(str::to_string)),
            attempts_left: Set(write.attempts_left),
            issue_id: Set(IssueId::random().0),
            issued_at: Set(now),
            expires_at: Set(expires_at),
            consumed_at: Set(None),
        };
        token::Entity::insert(model)
            .on_conflict(
                OnConflict::columns([token::Column::Purpose, token::Column::Subject])
                    .update_columns([
                        token::Column::Kind,
                        token::Column::TokenHash,
                        token::Column::Target,
                        token::Column::Binding,
                        token::Column::AttemptsLeft,
                        token::Column::IssueId,
                        token::Column::IssuedAt,
                        token::Column::ExpiresAt,
                        token::Column::ConsumedAt,
                    ])
                    .to_owned(),
            )
            .exec_without_returning(db)
            .await?;
        Ok(expires_at)
    }

    /// Finds the live link token for `secret` and `purpose` without consuming
    /// it, so the product can lock the owner's row before
    /// [`consume_link`](Self::consume_link), which takes the result. `None`
    /// for every kind of rejection.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn find_link<C: ConnectionTrait>(
        &self,
        db: &C,
        purpose: VerificationPurpose,
        secret: &LinkSecret,
        now: DateTime<Utc>,
    ) -> Result<Option<FoundLink>, VerificationError> {
        self.verify_schema(db).await?;
        let now = truncate_to_micros(now);
        let Some(row) = token::Entity::find()
            .filter(token::Column::TokenHash.eq(secret.hash.as_str()))
            .filter(token::Column::Purpose.eq(purpose.as_str()))
            .filter(token::Column::Kind.eq(TokenKind::Link.as_str()))
            .filter(token::Column::ConsumedAt.is_null())
            .filter(token::Column::ExpiresAt.gt(now))
            .one(db)
            .await?
        else {
            return Ok(None);
        };
        let token_hash = row.token_hash.clone();
        let issue_id = IssueId(row.issue_id.clone());
        Ok(Some(FoundLink {
            purpose,
            record: row.into_record()?,
            token_hash,
            issue_id,
        }))
    }

    /// Reads the live token of `purpose` and `subject` (link or code), for
    /// example to show or resend a pending email change. `None` when there is
    /// none, or it expired, was consumed or ran out of attempts. Never returns
    /// the secret.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn find_pending<C: ConnectionTrait>(
        &self,
        db: &C,
        purpose: VerificationPurpose,
        subject: &VerificationSubject,
        now: DateTime<Utc>,
    ) -> Result<Option<VerificationRecord>, VerificationError> {
        self.verify_schema(db).await?;
        let now = truncate_to_micros(now);
        token::Entity::find()
            .filter(token::Column::Purpose.eq(purpose.as_str()))
            .filter(token::Column::Subject.eq(subject.as_str()))
            .filter(token::Column::ConsumedAt.is_null())
            .filter(token::Column::ExpiresAt.gt(now))
            .filter(token::Column::AttemptsLeft.gt(0))
            .one(db)
            .await?
            .map(token::Model::into_record)
            .transpose()
    }

    /// Consumes a link [`find_link`](Self::find_link) found, returning its
    /// record, or `None` when it was consumed, superseded or expired
    /// (`now >= expires_at`) since.
    ///
    /// The consumption is one conditional `UPDATE` fenced on the found issue,
    /// so of concurrent consumers exactly one gets `Some`, and a token
    /// re-issued between the lookup and the update is not consumed. The
    /// record returned is the one stored with this very issue.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn consume_link<C: ConnectionTrait>(
        &self,
        db: &C,
        link: FoundLink,
        now: DateTime<Utc>,
    ) -> Result<Option<VerificationRecord>, VerificationError> {
        self.verify_schema(db).await?;
        let now = truncate_to_micros(now);
        let consumed = token::Entity::update_many()
            .col_expr(token::Column::ConsumedAt, Expr::value(Some(now)))
            .filter(token::Column::Purpose.eq(link.purpose.as_str()))
            .filter(token::Column::Subject.eq(link.record.subject.as_str()))
            .filter(token::Column::Kind.eq(TokenKind::Link.as_str()))
            .filter(token::Column::TokenHash.eq(link.token_hash.as_str()))
            .filter(token::Column::IssueId.eq(link.issue_id.0.as_str()))
            .filter(token::Column::ConsumedAt.is_null())
            .filter(token::Column::ExpiresAt.gt(now))
            .exec(db)
            .await?;
        Ok((consumed.rows_affected == 1).then_some(link.record))
    }

    /// Checks `code` against the live code of `purpose` and `subject` and
    /// consumes it on a match, returning the record; otherwise spends one
    /// attempt and returns `None`.
    ///
    /// `None` covers a wrong or malformed code, no code, an expired, consumed
    /// or superseded one, and one whose attempts are used up (the attempt
    /// that matches must be within the budget too). Commit the transaction
    /// after a `None` so the spent attempt sticks (see the module docs).
    /// Concurrent correct submissions: exactly one wins; the others neither
    /// win nor spend an attempt of the consumed code.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn consume_code<C: ConnectionTrait>(
        &self,
        db: &C,
        purpose: VerificationPurpose,
        subject: &VerificationSubject,
        code: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<VerificationRecord>, VerificationError> {
        self.verify_schema(db).await?;
        let now = truncate_to_micros(now);
        // Read the live code once and act on that very issue only: the match
        // and the miss both write fenced on its random issue id, so a
        // re-issue between the read and the write (even of the same code at
        // the same instant) is neither consumed with the old target nor
        // charged for a guess made against the old code.
        let row = token::Entity::find()
            .filter(token::Column::Purpose.eq(purpose.as_str()))
            .filter(token::Column::Subject.eq(subject.as_str()))
            .filter(token::Column::Kind.eq(TokenKind::Code.as_str()))
            .filter(token::Column::ConsumedAt.is_null())
            .filter(token::Column::ExpiresAt.gt(now))
            .filter(token::Column::AttemptsLeft.gt(0))
            .one(db)
            .await?;
        // The hash is computed and one fenced write is issued whether or not
        // a live code exists, so a check does the same work for a subject
        // with a code as for one without.
        let candidate = self.code_hash(purpose, subject, code)?;
        let matches = row.as_ref().is_some_and(|row| {
            is_code_shaped(code)
                && constant_time_eq(candidate.as_bytes(), row.token_hash.as_bytes())
        });
        // No issue id is empty, so without a live code the write matches nothing.
        let issue_id = row
            .as_ref()
            .map_or_else(String::new, |row| row.issue_id.clone());
        crate::pause_point!("verification.consume.after_read");
        let same_issue = || {
            token::Entity::update_many()
                .filter(token::Column::Purpose.eq(purpose.as_str()))
                .filter(token::Column::Subject.eq(subject.as_str()))
                .filter(token::Column::Kind.eq(TokenKind::Code.as_str()))
                .filter(token::Column::IssueId.eq(issue_id.as_str()))
                .filter(token::Column::ConsumedAt.is_null())
                .filter(token::Column::ExpiresAt.gt(now))
                .filter(token::Column::AttemptsLeft.gt(0))
        };
        if let Some(row) = row.filter(|_| matches) {
            let consumed = same_issue()
                .col_expr(token::Column::ConsumedAt, Expr::value(Some(now)))
                .exec(db)
                .await?;
            return if consumed.rows_affected == 1 {
                Ok(Some(row.into_record()?))
            } else {
                Ok(None)
            };
        }
        // A miss spends one attempt of the code it was checked against; one
        // atomic decrement, so concurrent misses are all counted.
        same_issue()
            .col_expr(
                token::Column::AttemptsLeft,
                Expr::col(token::Column::AttemptsLeft).sub(1),
            )
            .exec(db)
            .await?;
        Ok(None)
    }

    /// Withdraws the token of `purpose` and `subject`, if any (for example
    /// when a pending email change is cancelled). Returns whether a row was
    /// removed.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn revoke<C: ConnectionTrait>(
        &self,
        db: &C,
        purpose: VerificationPurpose,
        subject: &VerificationSubject,
    ) -> Result<bool, VerificationError> {
        self.verify_schema(db).await?;
        let deleted = token::Entity::delete_many()
            .filter(token::Column::Purpose.eq(purpose.as_str()))
            .filter(token::Column::Subject.eq(subject.as_str()))
            .exec(db)
            .await?;
        Ok(deleted.rows_affected > 0)
    }

    /// Starts a `cooldown` for `purpose` and `key` unless one is running.
    ///
    /// The decision is atomic: of concurrent calls for one key while no
    /// cooldown runs, exactly one gets [`CooldownDecision::Allowed`].
    /// `retry_after_seconds` is measured from this call's `now` and never
    /// exceeds `cooldown`. A
    /// cooldown ends at exactly `now + cooldown`: a call at that instant is
    /// allowed. A running cooldown is never extended by refused calls.
    ///
    /// Inside a product transaction, the cooldown row stays locked until the
    /// transaction ends and rolling back cancels the cooldown start, so a
    /// request whose work failed does not leave a cooldown behind.
    ///
    /// # Errors
    ///
    /// Returns [`VerificationError::InvalidPolicy`] when `now + cooldown` is
    /// not a representable time, a schema or database error.
    pub async fn try_start_cooldown<C: ConnectionTrait>(
        &self,
        db: &C,
        purpose: VerificationPurpose,
        key: &CooldownKey,
        cooldown: Lifetime,
        now: DateTime<Utc>,
    ) -> Result<CooldownDecision, VerificationError> {
        self.verify_schema(db).await?;
        let now = truncate_to_micros(now);
        let digest = key.digest.as_str();
        let available_at = cooldown.after(now)?;
        // One statement decides: insert the row, or take over an ended
        // cooldown, stamping it with this call's random holder. It takes the
        // row lock directly (no read-then-write and no shared-then-exclusive
        // lock upgrade, which deadlocks concurrent starts on MySQL).
        let holder = random_hex_128();
        db.execute_raw(cooldown_upsert(
            db.get_database_backend(),
            purpose,
            digest,
            available_at,
            &holder,
            now,
        ))
        .await?;
        crate::pause_point!("verification.cooldown.after_upsert");
        // Whoever's holder is on the row started the running cooldown. The
        // locking read sees the latest row even under MySQL's repeatable read.
        let current = cooldown::Entity::find()
            .filter(cooldown::Column::Purpose.eq(purpose.as_str()))
            .filter(cooldown::Column::SubjectDigest.eq(digest))
            .one_for_update(db)
            .await?;
        Ok(match current {
            Some(current) if current.holder == holder => CooldownDecision::Allowed,
            // Capped at one period: a start that stalled until another took
            // over after it would otherwise report the takeover's whole
            // period plus its own stall.
            Some(current) if current.available_at > now => CooldownDecision::CoolingDown {
                retry_after_seconds: retry_after_seconds(std::cmp::min(
                    current.available_at - now,
                    cooldown.as_chrono(),
                )),
            },
            // Removed or ended by another writer between the two statements
            // (a cleanup, a takeover after this call's own start): refuse
            // rather than risk a second start in one period.
            Some(_) | None => CooldownDecision::CoolingDown {
                retry_after_seconds: retry_after_seconds(cooldown.as_chrono()),
            },
        })
    }

    /// Codes are keyed-hashed with their purpose and subject, so equal codes
    /// of different owners never share a hash, a code hash is never a link
    /// hash, and the table alone does not reveal a code.
    fn code_hash(
        &self,
        purpose: VerificationPurpose,
        subject: &VerificationSubject,
        code: &str,
    ) -> Result<String, VerificationError> {
        aster_forge_crypto::hmac_sha256_hex(
            &self.code_key.0,
            format!("code\n{}\n{}\n{code}", purpose.as_str(), subject.as_str()).as_bytes(),
        )
        .map_err(|_| VerificationError::InvalidCodeHashKey)
    }

    /// Deletes tokens expired before `now` and cooldowns that ended before
    /// `now`, returning the number of rows removed. Consumed tokens are kept
    /// until they expire, then removed too.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn delete_expired<C: ConnectionTrait>(
        &self,
        db: &C,
        now: DateTime<Utc>,
    ) -> Result<u64, VerificationError> {
        self.verify_schema(db).await?;
        let now = truncate_to_micros(now);
        let tokens = token::Entity::delete_many()
            .filter(token::Column::ExpiresAt.lte(now))
            .exec(db)
            .await?;
        let cooldowns = cooldown::Entity::delete_many()
            .filter(cooldown::Column::AvailableAt.lte(now))
            .exec(db)
            .await?;
        Ok(tokens.rows_affected + cooldowns.rows_affected)
    }
}

struct TokenWrite<'a> {
    purpose: VerificationPurpose,
    subject: &'a VerificationSubject,
    target: Option<&'a VerificationTarget>,
    ttl: Lifetime,
    now: DateTime<Utc>,
    kind: TokenKind,
    token_hash: String,
    attempts_left: i32,
}

/// Whole seconds in `remaining`, rounded up, at least 1.
fn retry_after_seconds(remaining: chrono::Duration) -> u64 {
    let micros = std::cmp::max(remaining.num_microseconds().unwrap_or(i64::MAX), 1);
    u64::try_from(micros).map_or(1, |micros| std::cmp::max(micros.div_ceil(1_000_000), 1))
}

/// Every backend stores microseconds; comparing against a nanosecond `now`
/// would make boundaries depend on the backend.
fn truncate_to_micros(now: DateTime<Utc>) -> DateTime<Utc> {
    use chrono::SubsecRound as _;
    now.trunc_subsecs(6)
}

fn random_link_secret() -> String {
    use base64::Engine as _;
    use rand::RngExt as _;
    let bytes: [u8; LINK_SECRET_BYTES] = rand::rng().random();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn random_code(digits: u8) -> String {
    use rand::RngExt as _;
    let mut rng = rand::rng();
    (0..digits)
        .map(|_| char::from(b'0' + rng.random_range(0..10_u8)))
        .collect()
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0_u8, |difference, (a, b)| difference | (a ^ b))
            == 0
}

/// 128 random bits as hex: a token issue id or a cooldown holder.
fn random_hex_128() -> String {
    use rand::RngExt as _;
    let bytes: [u8; 16] = rand::rng().random();
    aster_forge_crypto::bytes_to_hex(&bytes)
}

/// Inserts the cooldown row, or restarts it when the running cooldown ended
/// (`available_at <= now`); otherwise leaves it untouched. `MySQL` assigns
/// left to right, so `holder` is assigned while `available_at` still holds
/// the old value.
fn cooldown_upsert(
    backend: DatabaseBackend,
    purpose: VerificationPurpose,
    digest: &str,
    available_at: DateTime<Utc>,
    holder: &str,
    now: DateTime<Utc>,
) -> Statement {
    let insert: Vec<sea_orm::Value> = vec![
        purpose.as_str().into(),
        digest.into(),
        available_at.into(),
        holder.into(),
    ];
    match backend {
        DatabaseBackend::MySql => {
            let mut values = insert;
            values.extend([now.into(), holder.into(), now.into(), available_at.into()]);
            Statement::from_sql_and_values(
                backend,
                "INSERT INTO aster_forge_verification_cooldowns (purpose, subject_digest, available_at, holder) \
                 VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE \
                 holder = IF(available_at <= ?, ?, holder), \
                 available_at = IF(available_at <= ?, ?, available_at)",
                values,
            )
        }
        DatabaseBackend::Postgres => {
            let mut values = insert;
            values.push(now.into());
            Statement::from_sql_and_values(
                backend,
                "INSERT INTO aster_forge_verification_cooldowns (purpose, subject_digest, available_at, holder) \
                 VALUES ($1, $2, $3, $4) ON CONFLICT (purpose, subject_digest) DO UPDATE \
                 SET available_at = EXCLUDED.available_at, holder = EXCLUDED.holder \
                 WHERE aster_forge_verification_cooldowns.available_at <= $5",
                values,
            )
        }
        _ => {
            let mut values = insert;
            values.push(now.into());
            Statement::from_sql_and_values(
                backend,
                "INSERT INTO aster_forge_verification_cooldowns (purpose, subject_digest, available_at, holder) \
                 VALUES (?, ?, ?, ?) ON CONFLICT (purpose, subject_digest) DO UPDATE \
                 SET available_at = excluded.available_at, holder = excluded.holder \
                 WHERE aster_forge_verification_cooldowns.available_at <= ?",
                values,
            )
        }
    }
}

fn link_hash(secret: &str) -> String {
    aster_forge_crypto::sha256_hex(secret.as_bytes())
}

fn is_code_shaped(code: &str) -> bool {
    (usize::from(MIN_VERIFICATION_CODE_DIGITS)..=usize::from(MAX_VERIFICATION_CODE_DIGITS))
        .contains(&code.len())
        && code.bytes().all(|byte| byte.is_ascii_digit())
}

/// Builds the `aster_forge_verification_tokens` table.
#[doc(hidden)]
#[must_use]
pub fn create_verification_tokens_table(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(VERIFICATION_TOKENS_TABLE))
        .if_not_exists()
        .col(
            ColumnDef::new(Alias::new("purpose"))
                .string_len(64)
                .not_null(),
        )
        .col(subject_column(backend))
        .col(ColumnDef::new(Alias::new("kind")).string_len(8).not_null())
        .col(
            ColumnDef::new(Alias::new("token_hash"))
                .string_len(64)
                .not_null(),
        )
        .col(ColumnDef::new(Alias::new("target")).string_len(512).null())
        .col(ColumnDef::new(Alias::new("binding")).string_len(512).null())
        .col(
            ColumnDef::new(Alias::new("attempts_left"))
                .integer()
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new("issue_id"))
                .string_len(32)
                .not_null(),
        )
        .col(utc_datetime_column(backend, "issued_at").not_null())
        .col(utc_datetime_column(backend, "expires_at").not_null())
        .col(utc_datetime_column(backend, "consumed_at").null())
        .primary_key(
            Index::create()
                .col(Alias::new("purpose"))
                .col(Alias::new("subject")),
        )
        .to_owned()
}

/// Builds the index on `aster_forge_verification_tokens.token_hash`.
#[doc(hidden)]
#[must_use]
pub fn create_verification_tokens_hash_index() -> IndexCreateStatement {
    Index::create()
        .name(VERIFICATION_TOKENS_HASH_INDEX)
        .table(Alias::new(VERIFICATION_TOKENS_TABLE))
        .col(Alias::new("token_hash"))
        .if_not_exists()
        .to_owned()
}

/// Builds the index on `aster_forge_verification_tokens.expires_at`.
#[doc(hidden)]
#[must_use]
pub fn create_verification_tokens_expires_at_index() -> IndexCreateStatement {
    Index::create()
        .name(VERIFICATION_TOKENS_EXPIRES_AT_INDEX)
        .table(Alias::new(VERIFICATION_TOKENS_TABLE))
        .col(Alias::new("expires_at"))
        .if_not_exists()
        .to_owned()
}

/// Builds the `aster_forge_verification_cooldowns` table.
#[doc(hidden)]
#[must_use]
pub fn create_verification_cooldowns_table(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(VERIFICATION_COOLDOWNS_TABLE))
        .if_not_exists()
        .col(
            ColumnDef::new(Alias::new("purpose"))
                .string_len(64)
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new("subject_digest"))
                .string_len(64)
                .not_null(),
        )
        .col(utc_datetime_column(backend, "available_at").not_null())
        .col(
            ColumnDef::new(Alias::new("holder"))
                .string_len(32)
                .not_null(),
        )
        .primary_key(
            Index::create()
                .col(Alias::new("purpose"))
                .col(Alias::new("subject_digest")),
        )
        .to_owned()
}

/// Builds the index on `aster_forge_verification_cooldowns.available_at`.
#[doc(hidden)]
#[must_use]
pub fn create_verification_cooldowns_available_at_index() -> IndexCreateStatement {
    Index::create()
        .name(VERIFICATION_COOLDOWNS_AVAILABLE_AT_INDEX)
        .table(Alias::new(VERIFICATION_COOLDOWNS_TABLE))
        .col(Alias::new("available_at"))
        .if_not_exists()
        .to_owned()
}

/// `subject` compares byte for byte on every backend. `MySQL`'s default
/// collations ignore case and accents, which would merge `Abc` and `abc` into
/// one token row; the binary collation keeps them apart (surrounding spaces,
/// which its PAD SPACE rule would ignore, are rejected by
/// [`VerificationSubject::new`]).
fn subject_column(backend: DatabaseBackend) -> ColumnDef {
    let mut definition = ColumnDef::new(Alias::new("subject"));
    match backend {
        DatabaseBackend::MySql => {
            definition.custom(Alias::new(
                "varchar(191) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin",
            ));
        }
        _ => {
            definition.string_len(191);
        }
    }
    definition.not_null();
    definition
}

fn utc_datetime_column(backend: DatabaseBackend, column: &str) -> ColumnDef {
    let mut definition = ColumnDef::new(Alias::new(column));
    match backend {
        DatabaseBackend::MySql => {
            definition.custom(Alias::new("datetime(6)"));
        }
        _ => {
            definition.timestamp_with_time_zone();
        }
    }
    definition
}

mod token {
    use sea_orm::entity::prelude::*;

    use super::{VerificationError, VerificationRecord, VerificationSubject, VerificationTarget};

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_verification_tokens")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub purpose: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub subject: String,
        pub kind: String,
        pub token_hash: String,
        pub target: Option<String>,
        pub binding: Option<String>,
        pub attempts_left: i32,
        pub issue_id: String,
        pub issued_at: DateTimeUtc,
        pub expires_at: DateTimeUtc,
        pub consumed_at: Option<DateTimeUtc>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}

    impl Model {
        pub(super) fn into_record(self) -> Result<VerificationRecord, VerificationError> {
            Ok(VerificationRecord {
                subject: VerificationSubject::new(self.subject)?,
                target: match self.target {
                    Some(target) => Some(match self.binding {
                        Some(binding) => VerificationTarget::new(target)?.with_binding(binding)?,
                        None => VerificationTarget::new(target)?,
                    }),
                    None => None,
                },
                issued_at: self.issued_at,
                expires_at: self.expires_at,
            })
        }
    }
}

mod cooldown {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_verification_cooldowns")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub purpose: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub subject_digest: String,
        pub available_at: DateTimeUtc,
        pub holder: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

#[cfg(test)]
mod tests;
