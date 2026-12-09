//! What every auth domain shares: the identifiers ([`AccountId`], [`AccountPublicId`],
//! [`SessionVersion`], [`SessionId`], [`RefreshJti`]), the lock-order witness of auth writes
//! ([`AuthTxn`], [`AuthConnection`], [`stage`], feature `store`), the names of the accounts
//! domain's tables, and [`AuthError`].

mod error;
mod ids;
pub(crate) mod setting;
#[cfg(feature = "store")]
mod tables;
#[cfg(any(feature = "jwt", feature = "login-backoff"))]
pub(crate) mod time;
#[cfg(feature = "store")]
mod txn;

pub use error::{AuthError, Result};
#[cfg(feature = "jwt")]
pub(crate) use ids::validate_identifier;
pub use ids::{AccountId, AccountPublicId, AccountPublicIdError, SessionVersion};
#[cfg(feature = "jwt")]
pub use ids::{RefreshJti, SessionId};
#[cfg(feature = "store")]
pub use tables::{ACCOUNT_PROFILES_TABLE, ACCOUNTS_TABLE, PENDING_SIGN_INS_TABLE, SESSIONS_TABLE};
#[cfg(feature = "store")]
pub use txn::{AuthConnection, AuthTxn, Precedes, stage};
