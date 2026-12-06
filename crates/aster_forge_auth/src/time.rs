//! Auth's edge onto the one wall clock ([`aster_forge_utils::time::Clock`]).
//!
//! JWT claims and the login backoff count whole Unix seconds. The clock reads microseconds; the
//! conversion truncates here, once.

use aster_forge_utils::time::Clock;

use crate::{AuthError, Result};

/// The clock's reading in whole Unix seconds (rounded down).
///
/// # Errors
///
/// [`AuthError::InvalidPolicy`] when the clock reads before the Unix epoch: JWT `iat`/`exp` and
/// every other auth time are non-negative, so a pre-epoch clock is a misconfigured host, not a
/// time to sign or verify with.
pub(crate) fn unix_seconds(clock: &dyn Clock) -> Result<i64> {
    let seconds = clock.now().timestamp();
    if seconds < 0 {
        return Err(AuthError::InvalidPolicy);
    }
    Ok(seconds)
}
