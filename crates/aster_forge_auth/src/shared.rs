//! What every auth domain shares: the identifiers ([`AccountId`], [`AccountPublicId`],
//! [`SessionVersion`], [`SessionId`], [`RefreshJti`]), the lock-order witness of auth writes
//! ([`AuthTxn`], [`AuthConnection`], [`stage`], feature `accounts`), the names of the accounts
//! domain's tables, and [`AuthError`].

mod error;
mod ids;
pub(crate) mod setting;
#[cfg(feature = "accounts")]
mod tables;
#[cfg(any(feature = "tokens", feature = "credentials"))]
pub(crate) mod time;
#[cfg(feature = "accounts")]
mod txn;

pub use error::{AuthError, Result};
#[cfg(feature = "tokens")]
pub(crate) use ids::validate_identifier;
pub use ids::{AccountId, AccountPublicId, AccountPublicIdError, SessionVersion};
#[cfg(feature = "tokens")]
pub use ids::{RefreshJti, SessionId};
#[cfg(feature = "accounts")]
pub use tables::{ACCOUNT_PROFILES_TABLE, ACCOUNTS_TABLE, PENDING_SIGN_INS_TABLE, SESSIONS_TABLE};
#[cfg(feature = "accounts")]
pub use txn::{AuthConnection, AuthTxn, Precedes, stage};
