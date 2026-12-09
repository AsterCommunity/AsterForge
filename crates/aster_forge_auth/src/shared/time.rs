//! Auth's edge onto the wall-clock source ([`aster_forge_utils::time::TimeSource`]).
//!
//! JWT claims and the login backoff count whole Unix seconds. The source reads microseconds; the
//! conversion truncates here, once. This is one of Forge's documented exemptions from the rule
//! that time is read through `aster_forge_db::clock::Clock` (#404): no database lock precedes
//! these readings (a token's `iat`/`exp` leaves the process inside the token, the backoff counts
//! in a cache), and `aster_forge_auth`'s `tokens` feature does not depend on `aster_forge_db`.

use aster_forge_utils::time::TimeSource;

use crate::shared::{AuthError, Result};

/// The clock's reading in whole Unix seconds (rounded down).
///
/// # Errors
///
/// [`AuthError::InvalidPolicy`] when the clock reads before the Unix epoch: JWT `iat`/`exp` and
/// every other auth time are non-negative, so a pre-epoch clock is a misconfigured host, not a
/// time to sign or verify with.
pub(crate) fn unix_seconds(clock: &dyn TimeSource) -> Result<i64> {
    #[expect(
        clippy::disallowed_methods,
        reason = "exemption 2 of #404: JWT and login backoff times, read with no database lock and without aster_forge_db"
    )]
    let seconds = clock.now().timestamp();
    if seconds < 0 {
        return Err(AuthError::InvalidPolicy);
    }
    Ok(seconds)
}
