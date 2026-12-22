//! How long a claimed task's processing lease lasts ([`LeaseTtl`]).

use std::num::NonZeroU32;
use std::time::Duration;

use aster_forge_utils::time::LATEST_STORABLE;
use chrono::{DateTime, TimeDelta, Utc};

/// How long a claimed task's processing lease lasts: the lifetime a claim or heartbeat writes
/// (`expires_at`), the staleness after which another worker may reclaim the task
/// (`stale_before`), and, with the heartbeat interval, the in-memory renewal deadline.
///
/// It is a duration, never a time: Forge hands it to the product's claim and heartbeat stores,
/// which read their own `aster_forge_db::clock::Clock` after their locks and date the lease from
/// that reading (#404). Whole seconds, at least one, so no lease is born expired. A constant
/// lease is [`Self::secs`], checked at compile time:
///
/// ```
/// use aster_forge_tasks::LeaseTtl;
/// const LEASE: LeaseTtl = LeaseTtl::secs::<300>();
/// assert_eq!(LEASE.as_duration().as_secs(), 300);
/// ```
///
/// A lease known only at run time (a setting) is [`Self::from_secs`] with a `NonZeroU32`.
///
/// A lease lasts at most one day ([`LeaseTooLong`] otherwise): products lease tasks for seconds,
/// and the store treats a stored lease further out than the longest one as written outside it
/// (a sentinel such as 2038 or 2099), so the bound is real.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseTtl(NonZeroU32);

/// The longest lease, in seconds: one day.
pub(crate) const MAX_LEASE_SECS: u32 = 86_400;

/// A lease longer than one day was asked for ([`LeaseTtl::from_secs`]): a configuration mistake,
/// refused where the lease is built, at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a task lease lasts at most {max_secs} seconds (one day)")]
pub struct LeaseTooLong {
    /// The longest lease, in seconds.
    pub max_secs: u32,
}

impl LeaseTtl {
    /// A lease of `N` whole seconds, for a constant: a zero lease, or one longer than a day, does
    /// not compile (#435).
    ///
    /// ```compile_fail,E0080
    /// const NONE: aster_forge_tasks::LeaseTtl = aster_forge_tasks::LeaseTtl::secs::<0>();
    /// ```
    ///
    /// ```compile_fail,E0080
    /// const LONG: aster_forge_tasks::LeaseTtl = aster_forge_tasks::LeaseTtl::secs::<86_401>();
    /// ```
    #[must_use]
    pub const fn secs<const N: u32>() -> Self {
        const { assert!(N > 0, "a task lease lasts at least one second") };
        const { assert!(N <= MAX_LEASE_SECS, "a task lease lasts at most one day") };
        // The assertion above refuses `N == 0` at compile time, so `N - 1` never saturates.
        Self(NonZeroU32::MIN.saturating_add(N.saturating_sub(1)))
    }

    /// A lease of `secs` whole seconds, for a value known only at run time (a deserialized
    /// `NonZeroU32` setting); a constant lease is [`Self::secs`].
    ///
    /// # Errors
    ///
    /// [`LeaseTooLong`] for more than one day: refuse the configuration at startup.
    pub const fn from_secs(secs: NonZeroU32) -> std::result::Result<Self, LeaseTooLong> {
        if secs.get() > MAX_LEASE_SECS {
            return Err(LeaseTooLong {
                max_secs: MAX_LEASE_SECS,
            });
        }
        Ok(Self(secs))
    }

    /// The lease length.
    #[must_use]
    pub fn as_duration(self) -> Duration {
        Duration::from_secs(u64::from(self.0.get()))
    }

    fn delta(self) -> TimeDelta {
        TimeDelta::seconds(i64::from(self.0.get()))
    }

    /// The expiry a claim or heartbeat at `now` writes: `now` plus the lease, capped at
    /// [`LATEST_STORABLE`] so every backend stores it.
    #[must_use]
    pub fn expires_at(self, now: DateTime<Utc>) -> DateTime<Utc> {
        now.checked_add_signed(self.delta())
            .unwrap_or(LATEST_STORABLE)
            .min(LATEST_STORABLE)
    }

    /// The heartbeat time before which a processing task counts as abandoned at `now`, and may be
    /// reclaimed: `now` minus the lease, saturated at the earliest time chrono represents.
    #[must_use]
    pub fn stale_before(self, now: DateTime<Utc>) -> DateTime<Utc> {
        now.checked_sub_signed(self.delta())
            .unwrap_or(DateTime::<Utc>::MIN_UTC)
    }

    /// The in-memory renewal timeout that stops a worker whose heartbeats stopped landing: the
    /// lease minus one heartbeat interval (at least one second), floored at one second.
    ///
    /// For every lease of at least two seconds the timeout is strictly shorter than the lease,
    /// so the worker gives up before another one can reclaim the task. The one-second lease
    /// (and any heartbeat of at most half of it) is the boundary: both the heartbeat minimum and
    /// the one-second floor make the timeout equal the lease, so giving up coincides with
    /// expiry, and timer delay can push it later. A takeover then relies on the processing-token
    /// fence, which rejects every write of the superseded worker (`Stale`), not on this timeout.
    #[must_use]
    pub fn renewal_timeout(self, heartbeat_interval: Duration) -> Duration {
        self.as_duration()
            .saturating_sub(heartbeat_interval.max(Duration::from_secs(1)))
            .max(Duration::from_secs(1))
    }
}

#[cfg(test)]
mod tests;
