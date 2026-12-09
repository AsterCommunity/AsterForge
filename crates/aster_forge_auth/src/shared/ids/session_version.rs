//! [`SessionVersion`], the account-wide session generation.

use crate::shared::{AuthError, Result};

/// The account-wide session generation: every session token carries the version it was issued
/// at, and the product refuses a token whose version is not the account's current one. Advancing
/// it ends every session of the account. It never wraps: an exhausted generation fails instead of
/// reusing a version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct SessionVersion(u64);

impl SessionVersion {
    /// Wraps a nonnegative product generation value.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Returns the generation for product persistence.
    #[must_use]
    pub const fn value(self) -> u64 {
        self.0
    }

    /// Advances without saturating or wrapping.
    ///
    /// # Errors
    ///
    /// Returns `InvalidPolicy` when the generation is exhausted.
    pub fn next(self) -> Result<Self> {
        self.0
            .checked_add(1)
            .map(Self)
            .ok_or(AuthError::InvalidPolicy)
    }
}

#[cfg(test)]
mod tests;
