//! Accounts and the lock order of auth writes.
//!
//! [`AccountId`] is the product's account (user) id. Forge has no account table: every
//! Forge-owned auth row carries the product's id, with no foreign key across domains.
//! [`AccountPublicId`] is the account's public identity, a UUID v4 in the product's own column,
//! and the only JWT subject: the internal id never reaches a client. [`SessionVersion`] is the
//! account-wide session generation.
//!
//! `AccountPort` (feature `account-flows`) is the product's account table as Forge's account
//! flows use it, with the `Account` it reads.
//!
//! [`AuthTxn`] (feature `store`) is the witness of the global lock order of auth writes:
//!
//! **(open →) account → flow → mfa → cooldown → token → identity**
//!
//! Only [`with_auth_transaction`] makes one, at the start of the transaction it runs, and the
//! witness only moves forward ([`AuthTxn::account_locked`], [`AuthTxn::advance`]). Each store's
//! methods take the stage whose locks they take. So Forge's stores cannot lock an earlier stage
//! after a later one: building a witness, moving backwards, keeping an earlier stage or
//! controlling the transaction through the witness does not compile. The product's own SQL
//! (through [`AuthTxn::transaction`]) must keep the order itself, and lock the right account
//! row.

/// A product account (user) id. Every Forge-owned auth row stores it; Forge never keeps a
/// foreign key to the product's account table.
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

#[cfg(feature = "account-flows")]
pub use login::LoginAccount;
#[cfg(feature = "account-flows")]
pub use port::{
    Account, AccountKey, AccountPort, AccountStatus, Created, EmailChange, EmailVerification,
    Locked, NewAccount, PasswordChange,
};
pub use public_id::{AccountPublicId, AccountPublicIdError};
pub use session_version::SessionVersion;
#[cfg(feature = "store")]
pub use witness::{AuthTxn, Precedes, stage, with_auth_transaction};

#[cfg(feature = "account-flows")]
mod login;
#[cfg(feature = "account-flows")]
mod port;
mod public_id;
mod session_version;

#[cfg(feature = "store")]
mod witness;

#[cfg(test)]
mod tests;
