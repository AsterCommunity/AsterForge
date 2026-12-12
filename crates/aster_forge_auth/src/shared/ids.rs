//! The identifiers of auth: [`AccountId`] is the account (user) id, the `id` of Forge's account
//! table (`ACCOUNTS_TABLE`, feature `accounts`). Every Forge-owned auth row carries it; the MFA and
//! external identity tables reference it with `ON DELETE RESTRICT` keys. [`AccountPublicId`] is the
//! account's public identity, a UUID v4 in the product's own column, and the only JWT subject: the
//! internal id never reaches a client. [`SessionVersion`] is the account-wide session generation;
//! [`SessionId`] and [`RefreshJti`] (feature `accounts`) name a session and its single-use refresh.

#[cfg(feature = "accounts")]
use super::error::{AuthError, Result};
#[cfg(feature = "accounts")]
use serde::{Deserialize, Serialize};
#[cfg(feature = "accounts")]
use std::fmt;

pub use public_id::{AccountPublicId, AccountPublicIdError};
pub use session_version::SessionVersion;

mod public_id;
mod session_version;

#[cfg(test)]
mod tests;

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

#[cfg(feature = "accounts")]
macro_rules! identifier {
    ($name:ident, $doc:literal, $redact:expr) => {
        #[doc = $doc]
        #[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);
        impl $name {
            /// Constructs a nonempty identifier of at most 256 bytes without control characters.
            ///
            /// # Errors
            /// Returns `InvalidPolicy` for invalid identifiers. Deserialization applies the same
            /// checks, so signed JSON cannot bypass the constructor's invariants.
            pub fn new(value: impl Into<String>) -> Result<Self> {
                let value = value.into();
                validate_identifier(&value)?;
                Ok(Self(value))
            }
            /// Returns the storage/wire identity; never log refresh JTIs.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }
        impl TryFrom<String> for $name {
            type Error = AuthError;
            fn try_from(value: String) -> Result<Self> {
                Self::new(value)
            }
        }
        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }
        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_tuple(stringify!($name))
                    .field(&if $redact { "<redacted>" } else { &self.0 })
                    .finish()
            }
        }
    };
}

#[cfg(feature = "accounts")]
identifier!(
    SessionId,
    "Server-side session identity, distinct from its single-use refresh JTI.",
    false
);
#[cfg(feature = "accounts")]
identifier!(
    RefreshJti,
    "Single-use refresh identity. Debug output is always redacted.",
    true
);

#[cfg(feature = "accounts")]
pub(crate) fn validate_identifier(value: &str) -> Result<()> {
    if value.trim().is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
        return Err(AuthError::InvalidPolicy);
    }
    Ok(())
}
