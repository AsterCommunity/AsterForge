//! The schema names of the verification token and cooldown tables the frozen entries use. The
//! entities carry the same names as literals; a test pins them to these.

/// Verification token table.
pub(crate) const TABLE: &str = "aster_forge_auth_verification_tokens";
/// The encoded subject (primary key part 1).
pub(crate) const SUBJECT: &str = "subject";
/// The purpose (primary key part 2).
pub(crate) const PURPOSE: &str = "purpose";
/// `link` or `code`.
pub(crate) const KIND: &str = "kind";
/// The secret's hash.
pub(crate) const TOKEN_HASH: &str = "token_hash";
/// What the token carries.
pub(crate) const TARGET: &str = "target";
/// What the issuer re-checks.
pub(crate) const BINDING: &str = "binding";
/// Attempts left.
pub(crate) const ATTEMPTS_LEFT: &str = "attempts_left";
/// The issue's fence.
pub(crate) const ISSUE_ID: &str = "issue_id";
/// When it was issued.
pub(crate) const ISSUED_AT: &str = "issued_at";
/// When it expires.
pub(crate) const EXPIRES_AT: &str = "expires_at";
/// When it was consumed.
pub(crate) const CONSUMED_AT: &str = "consumed_at";
/// Every column, in table order.
#[cfg(test)]
pub(crate) const COLUMNS: &[&str] = &[
    SUBJECT,
    PURPOSE,
    KIND,
    TOKEN_HASH,
    TARGET,
    BINDING,
    ATTEMPTS_LEFT,
    ISSUE_ID,
    ISSUED_AT,
    EXPIRES_AT,
    CONSUMED_AT,
];
/// The primary key (`subject`, `purpose`), named as `SeaORM` names an entity's composite key.
pub(crate) const PRIMARY_KEY: &str = "pk-aster_forge_auth_verification_tokens";
/// Resolves a link's hash to at most one token.
pub(crate) const TOKEN_HASH_INDEX: &str = "idx_aster_forge_auth_verification_tokens_token_hash";
/// Cleanup of expired tokens.
pub(crate) const EXPIRES_AT_INDEX: &str = "idx_aster_forge_auth_verification_tokens_expires_at";

/// Verification cooldown table.
pub(crate) const COOLDOWN_TABLE: &str = "aster_forge_auth_verification_cooldowns";
/// The keyed digest of the cooldown's subject (primary key part 1, so an
/// account's cooldowns of every purpose are one key range).
pub(crate) const SUBJECT_DIGEST: &str = "subject_digest";
/// The period of the allowance window the slot belongs to, in seconds (primary key part 3).
pub(crate) const PERIOD_SECS: &str = "period_secs";
/// The slot's number within its window, from 0 (primary key part 4).
pub(crate) const SLOT: &str = "slot";
/// When the slot is free again.
pub(crate) const AVAILABLE_AT: &str = "available_at";
/// Every cooldown column, in table order.
#[cfg(test)]
pub(crate) const COOLDOWN_COLUMNS: &[&str] =
    &[SUBJECT_DIGEST, PURPOSE, PERIOD_SECS, SLOT, AVAILABLE_AT];
/// The cooldown primary key (`subject_digest`, `purpose`, `period_secs`, `slot`), named as
/// `SeaORM` names an entity's composite key.
pub(crate) const COOLDOWN_PRIMARY_KEY: &str = "pk-aster_forge_auth_verification_cooldowns";
/// Cleanup of slots that are free again.
pub(crate) const AVAILABLE_AT_INDEX: &str =
    "idx_aster_forge_auth_verification_cooldowns_available_at";
