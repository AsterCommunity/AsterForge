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
/// When the account purge of a deleted account finished (`AccountPurge`): `NULL` until then, and
/// for every live account. The purge's reconcile looks for deleted accounts without it.
pub(crate) const PURGED_AT: &str = "purged_at";
/// When the account was created.
pub(crate) const CREATED_AT: &str = "created_at";
/// Last change.
pub(crate) const UPDATED_AT: &str = "updated_at";
/// When an account a registration created awaiting activation is removed if it is still not
/// activated (the registration window's end); `NULL` for every other account.
pub(crate) const REGISTRATION_EXPIRES_AT: &str = "registration_expires_at";
/// Whether a password reset made the account's access review due.
pub(crate) const ACCESS_REVIEW_DUE: &str = "access_review_due";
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

/// Session table.
pub(crate) const SESSIONS_TABLE: &str = crate::SESSIONS_TABLE;
/// The `sid` (primary key).
pub(crate) const SESSION_ID: &str = "id";
/// The account the session belongs to.
pub(crate) const SESSION_ACCOUNT_ID: &str = "account_id";
/// The account's session version when the session was issued.
pub(crate) const SESSION_VERSION_AT_ISSUE: &str = "session_version";
/// The session's restriction, fixed at issue.
pub(crate) const SESSION_RESTRICTION: &str = "restriction";
/// When its user last proved who they are.
pub(crate) const SESSION_SIGNED_IN_AT: &str = "signed_in_at";
/// When the session was issued.
pub(crate) const SESSION_CREATED_AT: &str = "created_at";
/// When the current refresh token expires: the session's end unless rotated.
pub(crate) const SESSION_REFRESH_EXPIRES_AT: &str = "refresh_expires_at";
/// When the session was revoked.
pub(crate) const SESSION_REVOKED_AT: &str = "revoked_at";
/// The current refresh token's id.
pub(crate) const SESSION_CURRENT_REFRESH_JTI: &str = "current_refresh_jti";
/// When the current pair was issued.
pub(crate) const SESSION_CURRENT_ISSUED_AT: &str = "current_issued_at";
/// When the current access token expires.
pub(crate) const SESSION_CURRENT_ACCESS_EXPIRES_AT: &str = "current_access_expires_at";
/// The refresh token's id the last rotation replaced.
pub(crate) const SESSION_PREVIOUS_REFRESH_JTI: &str = "previous_refresh_jti";
/// When the last rotation happened.
pub(crate) const SESSION_ROTATED_AT: &str = "rotated_at";
/// How the client holds the session: `browser` (a JWT pair) or `bearer` (an opaque token).
pub(crate) const SESSION_KIND: &str = "kind";
/// A bearer session's token, hashed (SHA-256, hex).
pub(crate) const SESSION_TOKEN_HASH: &str = "token_hash";
/// Whether the first factor of a password reset opened the session (`SessionOrigin`): only such
/// a session finishes the access review that reset made due.
pub(crate) const SESSION_OPENED_BY_RESET: &str = "opened_by_reset";
/// A session's rows by account, live ones first.
pub(crate) const SESSIONS_ACCOUNT_INDEX: &str = "idx_aster_forge_auth_sessions_account";
/// Sessions by expiry, for the cleanup.
pub(crate) const SESSIONS_EXPIRY_INDEX: &str = "idx_aster_forge_auth_sessions_expiry";
/// The unique index on a bearer session's token hash.
pub(crate) const SESSIONS_TOKEN_HASH_INDEX: &str = "idx_aster_forge_auth_sessions_token_hash";
/// The check that keeps the two kinds' columns apart.
pub(crate) const SESSIONS_KIND_CHECK: &str = "ck_aster_forge_auth_sessions_kind";
/// The account a session belongs to.
pub(crate) const SESSIONS_ACCOUNT_KEY: &str = "fk_aster_forge_auth_sessions_account_id";

/// `aster_forge_auth_pending_sign_ins`.
pub(crate) const PENDING_TABLE: &str = crate::PENDING_SIGN_INS_TABLE;
/// The pending sign-in's id.
pub(crate) const PENDING_ID: &str = "id";
/// Its token, hashed (SHA-256, hex).
pub(crate) const PENDING_TOKEN_HASH: &str = "token_hash";
/// The account signing in.
pub(crate) const PENDING_ACCOUNT_ID: &str = "account_id";
/// The account's session version when the first factor passed.
pub(crate) const PENDING_SESSION_VERSION: &str = "session_version";
/// When the first factor passed.
pub(crate) const PENDING_CREATED_AT: &str = "created_at";
/// When the pending sign-in ends.
pub(crate) const PENDING_EXPIRES_AT: &str = "expires_at";
/// Whether the first factor was a password reset's: the session it completes into is then the
/// reset's.
pub(crate) const PENDING_OPENED_BY_RESET: &str = "opened_by_reset";
/// The unique index on the token hash.
pub(crate) const PENDING_TOKEN_HASH_INDEX: &str =
    "idx_aster_forge_auth_pending_sign_ins_token_hash";
/// Pending sign-ins by account, for the cap.
pub(crate) const PENDING_ACCOUNT_INDEX: &str = "idx_aster_forge_auth_pending_sign_ins_account";
/// Pending sign-ins by expiry, for the cleanup.
pub(crate) const PENDING_EXPIRY_INDEX: &str = "idx_aster_forge_auth_pending_sign_ins_expiry";
/// The account a pending sign-in belongs to.
pub(crate) const PENDING_ACCOUNT_KEY: &str = "fk_aster_forge_auth_pending_sign_ins_account_id";

/// Username hold table: a name a registration tried with a taken address, held for the
/// registration window.
pub(crate) const HOLD_TABLE: &str = "aster_forge_auth_username_holds";
/// The held username (primary key).
pub(crate) const HOLD_USERNAME: &str = "username";
/// Until when the name is held; the epoch for a claim's placeholder, which holds nothing.
pub(crate) const HELD_UNTIL: &str = "held_until";
/// Upkeep of expired holds.
pub(crate) const HELD_UNTIL_INDEX: &str = "idx_aster_forge_auth_username_holds_held_until";

/// The table whose one row says an account was created or imported here once.
pub(crate) const FIRST_ACCOUNT_TABLE: &str = "aster_forge_auth_first_account";
/// Its key, always 1.
pub(crate) const FIRST_ACCOUNT_ID: &str = "id";
/// When the first account was created.
pub(crate) const FIRST_ACCOUNT_CREATED_AT: &str = "created_at";

/// The invitation table (#683): one row per invitation an administrator issued.
pub(crate) const INVITATIONS_TABLE: &str = "aster_forge_auth_invitations";
/// The invitation's id (primary key).
pub(crate) const INVITATION_ID: &str = "id";
/// The invited address, normalized; `NULL` once accepted (the account has it then).
pub(crate) const INVITATION_EMAIL: &str = "email";
/// `pending`, `accepted` or `revoked` (an expiry is judged, not stored).
pub(crate) const INVITATION_STATUS: &str = "status";
/// The account that issued it; `NULL` for the server's command line.
pub(crate) const INVITATION_ISSUED_BY: &str = "issued_by";
/// The account its acceptance created.
pub(crate) const INVITATION_ACCEPTED_ACCOUNT_ID: &str = "accepted_account_id";
/// When it was issued.
pub(crate) const INVITATION_ISSUED_AT: &str = "issued_at";
/// When its link stops working.
pub(crate) const INVITATION_EXPIRES_AT: &str = "expires_at";
/// When it was accepted or revoked.
pub(crate) const INVITATION_ENDED_AT: &str = "ended_at";
/// The pending invitations of an address, for an issue's supersede.
pub(crate) const INVITATIONS_EMAIL_INDEX: &str = "idx_aster_forge_auth_invitations_email";
/// Invitations newest first, for an administrator's list.
pub(crate) const INVITATIONS_ISSUED_INDEX: &str = "idx_aster_forge_auth_invitations_issued";
