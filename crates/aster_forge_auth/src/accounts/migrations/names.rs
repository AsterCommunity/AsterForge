//! The schema names of the account and username hold tables the frozen entries use. The entities
//! carry the same names as literals; a test pins them to these.

/// Account table.
pub(crate) const TABLE: &str = crate::ACCOUNTS_TABLE;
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

/// Username hold table: a name registration tried with a taken address, held for the activation
/// link's lifetime.
pub(crate) const HOLD_TABLE: &str = "aster_forge_auth_username_holds";
/// The held username (primary key).
pub(crate) const HOLD_USERNAME: &str = "username";
/// Until when the name is held; the epoch for a claim's placeholder, which holds nothing.
pub(crate) const HELD_UNTIL: &str = "held_until";
/// Upkeep of expired holds.
pub(crate) const HELD_UNTIL_INDEX: &str = "idx_aster_forge_auth_username_holds_held_until";
