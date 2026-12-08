//! The schema names of the account table the frozen entry uses. The entity carries the same names
//! as literals; a test pins them to these.

/// Account table.
pub(crate) const TABLE: &str = "aster_forge_auth_accounts";
/// The internal id (primary key), the key product tables may reference (RFC 0001).
pub(crate) const ID: &str = "id";
/// The public id.
pub(crate) const PUBLIC_ID: &str = "public_id";
/// The username.
pub(crate) const USERNAME: &str = "username";
/// The normalized address.
pub(crate) const EMAIL: &str = "email";
/// Who stands behind the address.
pub(crate) const EMAIL_STANDING: &str = "email_standing";
/// When the address was proven.
pub(crate) const EMAIL_PROVEN_AT: &str = "email_proven_at";
/// The address of a pending email change.
pub(crate) const PENDING_EMAIL: &str = "pending_email";
/// The password's hash.
pub(crate) const PASSWORD_HASH: &str = "password_hash";
/// `active` or `disabled`.
pub(crate) const STATUS: &str = "status";
/// Whether a new password is due.
pub(crate) const MUST_CHANGE_PASSWORD: &str = "must_change_password";
/// The session generation.
pub(crate) const SESSION_VERSION: &str = "session_version";
/// When the account was deleted.
pub(crate) const DELETED_AT: &str = "deleted_at";
/// When the account was created.
pub(crate) const CREATED_AT: &str = "created_at";
/// Last change.
pub(crate) const UPDATED_AT: &str = "updated_at";
/// Every column, in table order.
#[cfg(test)]
pub(crate) const COLUMNS: &[&str] = &[
    ID,
    PUBLIC_ID,
    USERNAME,
    EMAIL,
    EMAIL_STANDING,
    EMAIL_PROVEN_AT,
    PENDING_EMAIL,
    PASSWORD_HASH,
    STATUS,
    MUST_CHANGE_PASSWORD,
    SESSION_VERSION,
    DELETED_AT,
    CREATED_AT,
    UPDATED_AT,
];
/// One account per public id.
pub(crate) const PUBLIC_ID_INDEX: &str = "idx_aster_forge_auth_accounts_public_id";
/// One account, live or deleted, per username.
pub(crate) const USERNAME_INDEX: &str = "idx_aster_forge_auth_accounts_username";
/// One live account per address (a deleted one has none).
pub(crate) const EMAIL_INDEX: &str = "idx_aster_forge_auth_accounts_email";
/// Lists of live or deleted accounts by age.
pub(crate) const CREATED_INDEX: &str = "idx_aster_forge_auth_accounts_created";
/// The same lists for one status.
pub(crate) const STATUS_INDEX: &str = "idx_aster_forge_auth_accounts_status";
