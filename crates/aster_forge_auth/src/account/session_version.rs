//! [`SessionVersion`], the account-wide session generation.

use crate::{AuthError, Result};

/// The account-wide session generation: every session token carries the version it was issued
/// at, and the product rejects a token whose version is not the account's current one. Bumping
/// it ends every session of the account. It never wraps: an exhausted generation fails instead
/// of reusing a version.
///
/// Outside the `jwt` feature too, because the account port (`AccountPort`, feature
/// `account-flows`) returns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "jwt", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "jwt", serde(transparent))]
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
    /// Returns `InvalidPolicy` when the generation is exhausted.
    pub fn next(self) -> Result<Self> {
        self.0
            .checked_add(1)
            .map(Self)
            .ok_or(AuthError::InvalidPolicy)
    }
}
