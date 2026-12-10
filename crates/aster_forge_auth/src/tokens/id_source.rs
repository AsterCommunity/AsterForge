//! Refresh and session id generation, crate-private: [`RandomIdSource`] in production,
//! deterministic sources in the crate's tests.

use crate::{RefreshJti, Result};

/// Supplies unpredictable refresh IDs in production and deterministic IDs in tests.
#[cfg(feature = "accounts")]
pub(crate) trait IdSource: Send + Sync {
    /// Generates the next refresh identifier.
    ///
    /// # Errors
    /// Returns a mechanism error when generation fails. Production sources must supply unique,
    /// unpredictable values; stores must also enforce JTI uniqueness.
    fn next_id(&self) -> Result<RefreshJti>;
}

/// Production ID source using the upstream UUID v4 implementation.
#[cfg(feature = "accounts")]
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct RandomIdSource;
#[cfg(feature = "accounts")]
impl IdSource for RandomIdSource {
    fn next_id(&self) -> Result<RefreshJti> {
        RefreshJti::new(uuid::Uuid::new_v4().to_string())
    }
}
