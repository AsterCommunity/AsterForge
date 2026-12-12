//! What every auth domain shares: the identifiers ([`AccountId`], [`AccountPublicId`],
//! [`SessionVersion`], and with feature `accounts` `SessionId` and `RefreshJti`), [`AuthError`], and
//! with feature `accounts` the lock-order witness of auth writes (`AuthTxn`, opened by an
//! `AuthConnection`, and its `stage`s) and the names of the accounts domain's tables.

mod error;
mod ids;
#[cfg(all(feature = "accounts", feature = "migrations"))]
pub(crate) mod report;
pub(crate) mod setting;
#[cfg(feature = "accounts")]
mod tables;
#[cfg(feature = "accounts")]
pub(crate) mod time;
#[cfg(feature = "accounts")]
mod txn;

pub use error::{AuthError, Result};
#[cfg(feature = "accounts")]
pub(crate) use ids::validate_identifier;
pub use ids::{AccountId, AccountPublicId, AccountPublicIdError, SessionVersion};
#[cfg(feature = "accounts")]
pub use ids::{RefreshJti, SessionId};
#[cfg(feature = "accounts")]
pub use tables::{ACCOUNT_PROFILES_TABLE, ACCOUNTS_TABLE, PENDING_SIGN_INS_TABLE, SESSIONS_TABLE};
#[cfg(feature = "accounts")]
pub use txn::{AuthConnection, AuthTxn, Precedes, stage};
