//! The names of the tables of the accounts domain (feature `accounts`): the account table, the
//! sessions and pending sign-ins Forge writes, and the products' profile table.

/// The account table (feature `accounts`), the parent of every foreign key to an account: such a key
/// references its `id`, `ON DELETE RESTRICT`. A deleted account's row stays; only an account that
/// never activated within its registration window is removed, after the product's
/// `AccountHooks::remove_unactivated_in` cleared what points at it.
pub const ACCOUNTS_TABLE: &str = "aster_forge_auth_accounts";

/// The session table (feature `accounts`): every session of an account, browser or launcher,
/// written only by the kernel. Products keep their per-session extras in a table of their own,
/// keyed by the session's `sid` (this table's `id`).
pub const SESSIONS_TABLE: &str = "aster_forge_auth_sessions";

/// The pending sign-in table (feature `accounts`): a sign-in waiting for its second factor between
/// two requests, written only by the kernel. Products keep their per-sign-in extras (return path,
/// address, browser binding) in a table of their own, keyed by its `id`.
pub const PENDING_SIGN_INS_TABLE: &str = "aster_forge_auth_pending_sign_ins";

/// The products' profile table (feature `accounts`): what remains of a product's legacy `users` once
/// the account import moved the account columns out (`accounts::import::AccountImport::reshape`),
/// keyed by the account's `id`. A product table, not a Forge one; products name it from here in
/// their entity and their migrations.
pub const ACCOUNT_PROFILES_TABLE: &str = "account_profiles";
