//! The schema names of the MFA tables the frozen entries use. The entities carry the same names
//! as literals; a test pins them to these.

/// TOTP factor table.
pub(crate) const TOTP_TABLE: &str = "aster_forge_auth_totp_factors";
/// The account id (primary key; a key to the account table).
pub(crate) const ACCOUNT_ID: &str = "account_id";
/// The active secret, sealed.
pub(crate) const SECRET_ENVELOPE: &str = "secret_envelope";
/// When the active secret was confirmed.
pub(crate) const ENABLED_AT: &str = "enabled_at";
/// The replay marker.
pub(crate) const LAST_USED_STEP: &str = "last_used_step";
/// A secret being enrolled, sealed.
pub(crate) const PENDING_ENVELOPE: &str = "pending_envelope";
/// When the pending secret stops being confirmable.
pub(crate) const PENDING_EXPIRES_AT: &str = "pending_expires_at";
/// Last change.
pub(crate) const UPDATED_AT: &str = "updated_at";
/// Every TOTP column, in table order.
#[cfg(test)]
pub(crate) const TOTP_COLUMNS: &[&str] = &[
    ACCOUNT_ID,
    SECRET_ENVELOPE,
    ENABLED_AT,
    LAST_USED_STEP,
    PENDING_ENVELOPE,
    PENDING_EXPIRES_AT,
    UPDATED_AT,
];

/// Recovery code table.
pub(crate) const RECOVERY_TABLE: &str = "aster_forge_auth_recovery_codes";
/// Row id.
pub(crate) const ID: &str = "id";
/// The code's hash.
pub(crate) const CODE_HASH: &str = "code_hash";
/// When the code was used.
pub(crate) const USED_AT: &str = "used_at";
/// When the code was generated.
pub(crate) const CREATED_AT: &str = "created_at";
/// Every recovery-code column, in table order.
#[cfg(test)]
pub(crate) const RECOVERY_COLUMNS: &[&str] = &[ID, ACCOUNT_ID, CODE_HASH, USED_AT, CREATED_AT];
/// One code hash per account, and the lookup of consumption.
pub(crate) const RECOVERY_ACCOUNT_HASH_INDEX: &str =
    "idx_aster_forge_auth_recovery_codes_account_hash";
/// The TOTP factor's key to the account table.
pub(crate) const TOTP_ACCOUNT_KEY: &str = "fk_aster_forge_auth_totp_factors_account_id";
/// The recovery codes' key to the account table.
pub(crate) const RECOVERY_ACCOUNT_KEY: &str = "fk_aster_forge_auth_recovery_codes_account_id";
