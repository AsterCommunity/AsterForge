//! How long a cooldown lasts ([`CooldownPeriod`]).

use super::error::{CooldownField, CooldownStoreError, Result, invalid};
use crate::verification::VerificationFieldProblem;

/// Longest cooldown period: one day.
pub const MAX_COOLDOWN_SECS: u32 = 24 * 60 * 60;

/// How long a started cooldown refuses the next start, in whole seconds (1 to
/// [`MAX_COOLDOWN_SECS`]). It is configuration: it deserializes from a number of seconds and
/// refuses 0 and anything over the maximum while loading, so a bad value stops startup instead
/// of reaching a request.
///
/// ```
/// use aster_forge_auth::verification::CooldownPeriod;
///
/// let period: CooldownPeriod = serde_json::from_str("60").unwrap();
/// assert_eq!(period.as_secs(), 60);
/// assert!(serde_json::from_str::<CooldownPeriod>("0").is_err());
/// ```
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Deserialize, serde::Serialize,
)]
#[serde(try_from = "u32", into = "u32")]
pub struct CooldownPeriod(u32);

impl CooldownPeriod {
    /// A period of `secs` seconds.
    ///
    /// # Errors
    ///
    /// [`CooldownStoreError::InvalidEntry`] outside 1 to [`MAX_COOLDOWN_SECS`].
    pub const fn from_secs(secs: u32) -> Result<Self> {
        if secs == 0 || secs > MAX_COOLDOWN_SECS {
            return Err(invalid(
                CooldownField::Period,
                VerificationFieldProblem::OutOfRange {
                    min: 1,
                    max: MAX_COOLDOWN_SECS as u64,
                },
            ));
        }
        Ok(Self(secs))
    }

    /// The period in seconds.
    #[must_use]
    pub const fn as_secs(self) -> u32 {
        self.0
    }
}

impl TryFrom<u32> for CooldownPeriod {
    type Error = CooldownStoreError;

    fn try_from(secs: u32) -> Result<Self> {
        Self::from_secs(secs)
    }
}

impl From<CooldownPeriod> for u32 {
    fn from(period: CooldownPeriod) -> Self {
        period.0
    }
}
