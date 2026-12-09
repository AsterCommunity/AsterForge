//! Accounts and the lock order of auth writes.
//!
//! [`AccountId`] is the account (user) id: the `id` of Forge's account table
//! (`ACCOUNTS_TABLE`, feature `accounts`). Every Forge-owned auth row carries it; the MFA and
//! external identity tables reference it with `ON DELETE RESTRICT` keys.
//! [`AccountPublicId`] is the account's public identity, a UUID v4 in the product's own column,
//! and the only JWT subject: the internal id never reaches a client.
//!
//! [`AuthTxn`] (feature `store`) is the witness of the global lock order of auth writes:
//!
//! **(open →) account → flow → mfa → cooldown → token → identity**
//!
//! Only a transaction boundary over an [`AuthConnection`] makes one, at the start of the
//! transaction, and the witness only moves forward (an `accounts::AccountStore` lock, then
//! [`AuthTxn::advance`]). Each store's methods take the stage whose locks they take. So Forge's stores cannot lock an earlier stage
//! after a later one: building a witness, moving backwards, keeping an earlier stage or
//! controlling the transaction through the witness does not compile. The product's own SQL
//! (through [`AuthTxn::transaction`]) must keep the order itself.

/// An account (user) id: the `id` of Forge's account table, which products' profile rows and
/// Forge's MFA and external identity rows reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AccountId(i64);

impl AccountId {
    /// The account with the product's id `id`.
    #[must_use]
    pub const fn new(id: i64) -> Self {
        Self(id)
    }

    /// The product's id.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl std::fmt::Display for AccountId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

/// The accounts domain (feature `store`): the name of the account table's migration set and
/// `accounts::AccountStore`'s `ForgeStore::DOMAIN`. Another domain whose tables reference
/// accounts names it with `ForgeMigrationSet::requires`.
#[cfg(feature = "store")]
pub const ACCOUNTS_DOMAIN: aster_forge_db::schema::ReverseDns =
    aster_forge_db::schema::ReverseDns::new("com.astercosm.forge.auth.accounts");

/// The account table (feature `store`), the parent of every foreign key to an account: such a key
/// references its `id`, `ON DELETE RESTRICT` (account rows are never deleted).
#[cfg(feature = "store")]
pub const ACCOUNTS_TABLE: &str = "aster_forge_auth_accounts";

/// The session table (feature `accounts`): every session of an account, browser or launcher,
/// written only by the kernel. Products keep their per-session extras in a table of their own,
/// keyed by the session's `sid` (this table's `id`).
#[cfg(feature = "store")]
pub const SESSIONS_TABLE: &str = "aster_forge_auth_sessions";

/// The pending sign-in table (feature `accounts`): a sign-in waiting for its second factor between
/// two requests, written only by the kernel. Products keep their per-sign-in extras (return path,
/// address, browser binding) in a table of their own, keyed by its `id`.
#[cfg(feature = "store")]
pub const PENDING_SIGN_INS_TABLE: &str = "aster_forge_auth_pending_sign_ins";

/// The products' profile table (feature `store`): what remains of a product's legacy `users` once
/// the account import moved the account columns out (`accounts::import::AccountImport::reshape`),
/// keyed by the account's `id`. A product table, not a Forge one; products name it from here in
/// their entity and their migrations.
#[cfg(feature = "store")]
pub const ACCOUNT_PROFILES_TABLE: &str = "account_profiles";

pub use public_id::{AccountPublicId, AccountPublicIdError};
pub use session_version::SessionVersion;
#[cfg(feature = "store")]
pub use witness::{AuthConnection, AuthTxn, Precedes, stage};

mod public_id;
mod session_version;

#[cfg(feature = "store")]
mod witness;

#[cfg(test)]
mod tests;
