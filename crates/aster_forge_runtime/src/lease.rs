//! Runtime lease supervision for multi-instance services.
//!
//! A runtime lease protects process-level singleton groups such as schedulers,
//! cleanup loops, outbox dispatchers, and other background producers that must
//! run on only one service instance at a time. It is intentionally separate
//! from task-row processing leases: task leases protect one persisted work item,
//! while runtime leases decide which process is allowed to start a whole worker
//! group.
//!
//! The storage backend is abstracted by [`RuntimeLeaseStore`]. Database-backed
//! services use `RuntimeLeaseDbStore` (feature `store`); tests and other
//! deployments can provide their own implementation. The supervisor remains
//! conservative: if renewal fails or ownership is lost, it cancels the leased
//! workload before trying to acquire the lease again.
//!
//! # Guarantees
//!
//! The lease alone is advisory. A leader whose renewal stalls (slow or locked
//! database, process pause, clock skew between hosts) can keep running work
//! after another instance has taken over. Two mechanisms narrow and close
//! that window:
//!
//! - **Local deadline.** Every successful acquisition or renewal sets a
//!   deadline on the monotonic clock: the instant the request was sent, plus
//!   the TTL, minus the safety margin. When the deadline passes before a
//!   renewal succeeds, the supervisor cancels the workload token and stops the
//!   workload without waiting for the pending renewal call. Cancellation is
//!   cooperative: a workload that checks the token before each new unit of
//!   work stops starting new work at that point, while one that does not may
//!   still start work until `stop_workload` returns, and running work keeps
//!   running until the workload's own stop path ends it (for
//!   `BackgroundTasks`, abort after its shutdown grace). The deadline narrows the
//!   two-leader window but cannot close it for a write that is already in
//!   flight.
//! - **Fencing token.** Every acquisition increments the lease generation;
//!   renewal never does. The workload receives a [`RuntimeLeaseFence`] for its
//!   acquisition. A side-effecting write that checks the fence in the same
//!   transaction (see `RuntimeLeaseDbStore::check_fence_in`, feature `store`)
//!   is rejected once another acquisition has happened, which closes the
//!   window for guarded writes. Unguarded writes have no such protection.
//!
//! # Time
//!
//! The supervisor reads no wall clock: its deadlines are monotonic. The store reads the
//! wall-clock time it compares and writes from its own clock when it serves a call
//! (`RuntimeLeaseDbStore`: the clock set on the `ForgeReady` it was connected from), and dates
//! an acquisition or renewal to expire at [`runtime_lease_expires_at`] of that reading. That
//! reading follows the instant the request was sent, so the stored expiry is never earlier than
//! the local deadline assumes.

use std::fmt::Display;
use std::future::Future;
use std::time::Duration;

use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::time::LATEST_STORABLE;
use chrono::{DateTime, Utc};
use tokio_util::sync::CancellationToken;

/// Minimum lease TTL used when a caller provides a zero duration.
pub const DEFAULT_RUNTIME_LEASE_TTL: Duration = Duration::from_secs(30);
/// Minimum retry interval used when a caller provides a zero duration.
pub const DEFAULT_RUNTIME_LEASE_RETRY_INTERVAL: Duration = Duration::from_secs(5);
/// Divisor of the TTL used as the default local-deadline safety margin (one fifth).
const DEFAULT_SAFETY_MARGIN_DIVISOR: u32 = 5;

/// Runtime lease settings for one singleton worker group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeLeaseConfig {
    /// Stable lease key shared by all service instances.
    pub lease_id: String,
    /// This process's runtime id ([`RuntimeId::generate`], once at startup): a fresh value on
    /// every start keeps an old stuck process and its restarted successor apart.
    pub owner_id: RuntimeId,
    /// Time after which another owner may take over if renewals stop.
    pub ttl: Duration,
    /// Interval used by the current owner to renew the lease.
    pub renew_interval: Duration,
    /// Interval used by standby instances before attempting acquisition again.
    pub standby_retry_interval: Duration,
    /// Time subtracted from the TTL when computing the leader's local deadline.
    ///
    /// It should cover clock skew between hosts plus the time the workload
    /// needs to stop starting work. Zero selects one fifth of the TTL.
    pub safety_margin: Duration,
}

impl RuntimeLeaseConfig {
    /// Creates runtime lease settings with conservative default intervals.
    pub fn new(lease_id: impl Into<String>, owner_id: RuntimeId) -> Self {
        Self {
            lease_id: lease_id.into(),
            owner_id,
            ttl: DEFAULT_RUNTIME_LEASE_TTL,
            renew_interval: Duration::from_secs(10),
            standby_retry_interval: DEFAULT_RUNTIME_LEASE_RETRY_INTERVAL,
            safety_margin: Duration::ZERO,
        }
    }

    /// Sets the lease TTL.
    #[must_use]
    pub const fn ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// Sets the owner renewal interval.
    #[must_use]
    pub const fn renew_interval(mut self, renew_interval: Duration) -> Self {
        self.renew_interval = renew_interval;
        self
    }

    /// Sets the standby acquisition retry interval.
    #[must_use]
    pub const fn standby_retry_interval(mut self, standby_retry_interval: Duration) -> Self {
        self.standby_retry_interval = standby_retry_interval;
        self
    }

    /// Sets the local-deadline safety margin.
    #[must_use]
    pub const fn safety_margin(mut self, safety_margin: Duration) -> Self {
        self.safety_margin = safety_margin;
        self
    }

    fn effective_ttl(&self) -> Duration {
        if self.ttl.is_zero() {
            DEFAULT_RUNTIME_LEASE_TTL
        } else {
            self.ttl
        }
    }

    /// Renewal tick. Zero selects a third of the TTL. An explicit interval
    /// above three quarters of the TTL (including one at or above the TTL)
    /// is replaced by half the TTL: the gap between renewal and expiry must
    /// leave room for the safety margin, the renewal round trip and timer
    /// granularity, and a nearly-TTL interval would leave microseconds. Both
    /// derived values are floored at one second unless that would reach half
    /// the TTL, so a short TTL still renews well before its local deadline.
    fn effective_renew_interval(&self) -> Duration {
        let ttl = self.effective_ttl();
        let floor = Duration::from_secs(1).min(duration_half(ttl));
        if self.renew_interval.is_zero() {
            return duration_third(ttl).max(floor);
        }
        if self.renew_interval > ttl.saturating_sub(ttl / 4) {
            return duration_half(ttl).max(floor);
        }
        self.renew_interval
    }

    fn effective_standby_retry_interval(&self) -> Duration {
        if self.standby_retry_interval.is_zero() {
            DEFAULT_RUNTIME_LEASE_RETRY_INTERVAL
        } else {
            self.standby_retry_interval
        }
    }

    /// Margin actually subtracted from the TTL for the local deadline.
    ///
    /// Zero selects one fifth of the TTL. The margin is capped at half of
    /// `TTL - renew interval`, so a renewal sent on schedule has at least that
    /// half of the gap to complete before the deadline it must beat; a margin
    /// just below the gap would otherwise leave it almost no time. A renewal
    /// sent late (because the previous one returned late) only has the time
    /// left until the old deadline.
    fn effective_safety_margin(&self) -> Duration {
        let ttl = self.effective_ttl();
        let margin = if self.safety_margin.is_zero() {
            ttl / DEFAULT_SAFETY_MARGIN_DIVISOR
        } else {
            self.safety_margin
        };
        let renewal_gap = ttl.saturating_sub(self.effective_renew_interval());
        margin.min(renewal_gap / 2)
    }

    /// Local deadline for a lease whose acquire or renew request was sent at `sent_at`.
    ///
    /// `None` means the deadline is beyond the monotonic clock's range, which
    /// only happens for absurd TTLs that never expire in practice.
    fn local_deadline(&self, sent_at: tokio::time::Instant) -> Option<tokio::time::Instant> {
        sent_at.checked_add(
            self.effective_ttl()
                .saturating_sub(self.effective_safety_margin()),
        )
    }
}

/// The expiry of a lease acquired or renewed at `now` for `ttl`: `now + ttl` with `ttl` rounded
/// **up** to whole microseconds (the stored precision), so a positive TTL always expires after
/// `now`, and held at [`LATEST_STORABLE`] when the sum would pass it (an absurd TTL is a lease
/// that never expires in practice, never a panic or an unstorable time).
///
/// Every [`RuntimeLeaseStore`] dates an acquisition and a renewal with it, from its own reading
/// of its clock (whole microseconds, so the expiry is too).
#[must_use]
pub fn runtime_lease_expires_at(now: DateTime<Utc>, ttl: Duration) -> DateTime<Utc> {
    i64::try_from(ttl.as_nanos().div_ceil(1_000))
        .ok()
        .map(chrono::Duration::microseconds)
        .and_then(|ttl| now.checked_add_signed(ttl))
        .map_or(LATEST_STORABLE, |at| at.min(LATEST_STORABLE))
}

/// Acquisition request passed to a runtime lease store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeLeaseClaim<'a> {
    /// Stable lease key shared by all service instances.
    pub lease_id: &'a str,
    /// The claiming process's runtime id.
    pub owner_id: &'a RuntimeId,
    /// How long an acquisition lasts: the store stores
    /// [`runtime_lease_expires_at`]`(now, ttl)` for its own reading `now`.
    pub ttl: Duration,
}

/// One acquisition of a runtime lease, handed to the leased workload.
///
/// `generation` increases on every successful acquisition (including the same
/// owner reacquiring after it lost or released the lease) and never on
/// renewal. A side-effecting write guarded by this fence is valid only while
/// the stored generation still equals `generation`; see the module
/// documentation for the guarantees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeLeaseFence {
    /// Stable lease key shared by all service instances.
    pub lease_id: String,
    /// The runtime id of the process that acquired the lease.
    pub owner_id: RuntimeId,
    /// Lease generation assigned to this acquisition (starts at 1).
    pub generation: i64,
}

/// The holder of a lease as stored: who holds it, under which acquisition, until when.
///
/// Reported by a standby acquisition (the process that holds the lease instead of the caller)
/// and by `RuntimeLeaseDbStore::current_holder` (feature `store`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeLeaseOwner {
    /// The owner id the active process stored, as stored: a runtime id when a process of this
    /// version stored it, any text a row imported from the legacy table carried.
    pub owner_id: String,
    /// Generation of that owner's acquisition (its fence's generation).
    pub generation: i64,
    /// Current expiry timestamp for that owner.
    pub expires_at: DateTime<Utc>,
}

/// Result of one acquisition attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeLeaseAcquire {
    /// The caller owns the lease and may start the singleton worker group.
    Acquired {
        /// Generation assigned to this acquisition; strictly greater than any
        /// generation previously assigned for the same lease.
        generation: i64,
    },
    /// Another owner still holds the lease.
    Standby {
        /// Current owner details when available.
        owner: Option<RuntimeLeaseOwner>,
    },
}

impl RuntimeLeaseAcquire {
    /// Returns whether the caller acquired ownership.
    #[must_use]
    pub const fn acquired(&self) -> bool {
        matches!(self, Self::Acquired { .. })
    }
}

/// Store contract used by runtime lease supervisors.
///
/// The store reads the current time from its own clock when it serves a call; callers pass no
/// time (see the [module documentation](self)).
#[async_trait::async_trait]
pub trait RuntimeLeaseStore: Send + Sync + 'static {
    /// Store error type.
    type Error: Display + Send + Sync + 'static;

    /// Attempts to acquire the lease for the caller.
    ///
    /// Another owner's lease is taken over only once it has expired at the store's reading
    /// `now` (`expires_at <= now`); an acquisition stores
    /// [`runtime_lease_expires_at`]`(now, claim.ttl)`. Every successful acquisition must store and return a generation
    /// strictly greater than the previous one for this lease, including when
    /// the same owner reacquires. Generations must survive release.
    async fn try_acquire(
        &self,
        claim: RuntimeLeaseClaim<'_>,
    ) -> Result<RuntimeLeaseAcquire, Self::Error>;

    /// Renews an owned lease to expire at [`runtime_lease_expires_at`]`(now, ttl)` for the
    /// store's reading `now`, and returns whether ownership was still held.
    ///
    /// Matches lease id, owner id and generation, and never changes the generation.
    async fn renew(&self, fence: &RuntimeLeaseFence, ttl: Duration) -> Result<bool, Self::Error>;

    /// Releases an owned lease during cooperative shutdown.
    ///
    /// Matches lease id, owner id and generation and makes the lease
    /// immediately acquirable while keeping its generation, so the next
    /// acquisition still receives a higher generation. Once a release for a
    /// fence has succeeded, every later `renew` with that fence must return
    /// `Ok(false)`, including a renewal that was sent before the release but
    /// reaches the store after it (dropping a renewal future does not recall
    /// the request). Custom stores must uphold this as `RuntimeLeaseDbStore`
    /// does with its release marker.
    async fn release(&self, fence: &RuntimeLeaseFence) -> Result<(), Self::Error>;
}

/// Runs one singleton worker group behind a runtime lease.
///
/// The supervisor stays alive until `shutdown_token` is cancelled. Standby
/// instances retry acquisition periodically. The active owner renews its lease;
/// if renewal fails, reports lost ownership, or does not succeed before the
/// local deadline, the workload is cancelled and stopped before the supervisor
/// returns to standby mode. `start_workload` receives the workload's
/// cancellation token and the [`RuntimeLeaseFence`] of this acquisition.
pub async fn run_runtime_lease_supervisor<Store, StartFn, Workload, StopFn, StopFut>(
    store: Store,
    config: RuntimeLeaseConfig,
    shutdown_token: CancellationToken,
    mut start_workload: StartFn,
    mut stop_workload: StopFn,
) where
    Store: RuntimeLeaseStore,
    StartFn: FnMut(CancellationToken, RuntimeLeaseFence) -> Workload + Send,
    StopFn: FnMut(Workload) -> StopFut + Send,
    StopFut: Future<Output = ()> + Send,
{
    while !shutdown_token.is_cancelled() {
        let sent_at = tokio::time::Instant::now();
        let claim = RuntimeLeaseClaim {
            lease_id: &config.lease_id,
            owner_id: &config.owner_id,
            ttl: config.effective_ttl(),
        };

        match store.try_acquire(claim).await {
            Ok(RuntimeLeaseAcquire::Acquired { generation }) => {
                tracing::info!(
                    lease_id = %config.lease_id,
                    owner_id = %config.owner_id,
                    generation,
                    "runtime lease acquired"
                );
                let fence = RuntimeLeaseFence {
                    lease_id: config.lease_id.clone(),
                    owner_id: config.owner_id.clone(),
                    generation,
                };
                if shutdown_token.is_cancelled() {
                    // Shutdown arrived while the acquisition was in flight.
                    release_on_shutdown(&store, &fence).await;
                    continue;
                }
                if config
                    .local_deadline(sent_at)
                    .is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
                {
                    tracing::warn!(
                        lease_id = %config.lease_id,
                        owner_id = %config.owner_id,
                        generation,
                        "runtime lease acquisition returned after its local deadline; releasing it and backing off"
                    );
                    // Release (bounded, best effort) so a persistently slow
                    // acquirer does not hold the lease against healthy standbys,
                    // then wait like a standby before trying again.
                    match tokio::time::timeout(
                        config.effective_renew_interval(),
                        store.release(&fence),
                    )
                    .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => tracing::warn!(
                            lease_id = %config.lease_id,
                            owner_id = %config.owner_id,
                            error = %error,
                            "failed to release a late runtime lease acquisition"
                        ),
                        Err(_) => tracing::warn!(
                            lease_id = %config.lease_id,
                            owner_id = %config.owner_id,
                            "releasing a late runtime lease acquisition timed out"
                        ),
                    }
                    sleep_or_shutdown(config.effective_standby_retry_interval(), &shutdown_token)
                        .await;
                    continue;
                }
                run_owned_runtime_lease(
                    &store,
                    &config,
                    fence,
                    sent_at,
                    shutdown_token.clone(),
                    &mut start_workload,
                    &mut stop_workload,
                )
                .await;
            }
            Ok(RuntimeLeaseAcquire::Standby { owner }) => {
                if let Some(owner) = owner {
                    tracing::debug!(
                        lease_id = %config.lease_id,
                        owner_id = %config.owner_id,
                        active_owner_id = %owner.owner_id,
                        active_expires_at = %owner.expires_at,
                        "runtime lease held by another owner"
                    );
                }
                sleep_or_shutdown(config.effective_standby_retry_interval(), &shutdown_token).await;
            }
            Err(error) => {
                tracing::warn!(
                    lease_id = %config.lease_id,
                    owner_id = %config.owner_id,
                    error = %error,
                    "runtime lease acquisition failed"
                );
                sleep_or_shutdown(config.effective_standby_retry_interval(), &shutdown_token).await;
            }
        }
    }
}

/// Why an owned lease stopped.
enum OwnedLeaseExit {
    Shutdown,
    DeadlinePassed,
    Lost,
    RenewFailed,
}

async fn run_owned_runtime_lease<Store, StartFn, Workload, StopFn, StopFut>(
    store: &Store,
    config: &RuntimeLeaseConfig,
    fence: RuntimeLeaseFence,
    acquire_sent_at: tokio::time::Instant,
    shutdown_token: CancellationToken,
    start_workload: &mut StartFn,
    stop_workload: &mut StopFn,
) where
    Store: RuntimeLeaseStore,
    StartFn: FnMut(CancellationToken, RuntimeLeaseFence) -> Workload + Send,
    StopFn: FnMut(Workload) -> StopFut + Send,
    StopFut: Future<Output = ()> + Send,
{
    let workload_token = CancellationToken::new();
    let workload = start_workload(workload_token.clone(), fence.clone());
    let exit = renew_until_exit(store, config, &fence, acquire_sent_at, &shutdown_token).await;

    match exit {
        // Shutdown is the cooperative path and renewal errors were already logged.
        OwnedLeaseExit::Shutdown | OwnedLeaseExit::RenewFailed => {}
        OwnedLeaseExit::DeadlinePassed => tracing::warn!(
            lease_id = %fence.lease_id,
            owner_id = %fence.owner_id,
            generation = fence.generation,
            "runtime lease local deadline passed before renewal succeeded; stopping workload"
        ),
        OwnedLeaseExit::Lost => tracing::warn!(
            lease_id = %fence.lease_id,
            owner_id = %fence.owner_id,
            generation = fence.generation,
            "runtime lease ownership lost"
        ),
    }
    workload_token.cancel();
    stop_workload(workload).await;

    // Shutdown may also arrive while the workload is stopping after a lost
    // deadline or renewal; release then too, so a renewal that succeeded
    // in the store does not hold the lease until it expires. A stale fence
    // cannot touch a lease another instance has taken over.
    if matches!(exit, OwnedLeaseExit::Shutdown) || shutdown_token.is_cancelled() {
        release_on_shutdown(store, &fence).await;
    }
}

async fn release_on_shutdown<Store: RuntimeLeaseStore>(store: &Store, fence: &RuntimeLeaseFence) {
    if let Err(error) = store.release(fence).await {
        tracing::warn!(
            lease_id = %fence.lease_id,
            owner_id = %fence.owner_id,
            error = %error,
            "failed to release runtime lease during shutdown"
        );
    }
}

/// Renews the lease until shutdown, loss, a renewal error, or the local deadline.
///
/// The deadline races both the idle wait and the renewal call itself, so a
/// stalled store cannot keep the workload running past it. Renewals are sent
/// every renew interval measured from the previous send, so a slow but
/// successful renewal does not push the next one toward the deadline.
async fn renew_until_exit<Store: RuntimeLeaseStore>(
    store: &Store,
    config: &RuntimeLeaseConfig,
    fence: &RuntimeLeaseFence,
    acquire_sent_at: tokio::time::Instant,
    shutdown_token: &CancellationToken,
) -> OwnedLeaseExit {
    let renew_interval = config.effective_renew_interval();
    let mut deadline = config.local_deadline(acquire_sent_at);
    let mut next_send = acquire_sent_at.checked_add(renew_interval);

    loop {
        tokio::select! {
            biased;
            () = shutdown_token.cancelled() => return OwnedLeaseExit::Shutdown,
            () = sleep_until_or_forever(deadline) => return OwnedLeaseExit::DeadlinePassed,
            () = sleep_until_or_forever(next_send) => {}
        }

        let sent_at = tokio::time::Instant::now();
        let result = tokio::select! {
            biased;
            () = shutdown_token.cancelled() => return OwnedLeaseExit::Shutdown,
            () = sleep_until_or_forever(deadline) => return OwnedLeaseExit::DeadlinePassed,
            result = store.renew(fence, config.effective_ttl()) => result,
        };
        match result {
            Ok(true) => {
                // The renewal may resolve in the same poll in which the old
                // deadline elapsed, before its timer fired: a renewal that
                // lands after the deadline must not extend it.
                if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                    return OwnedLeaseExit::DeadlinePassed;
                }
                deadline = config.local_deadline(sent_at);
                next_send = sent_at.checked_add(renew_interval);
                tracing::trace!(
                    lease_id = %fence.lease_id,
                    owner_id = %fence.owner_id,
                    generation = fence.generation,
                    "runtime lease renewed"
                );
            }
            Ok(false) => return OwnedLeaseExit::Lost,
            Err(error) => {
                tracing::warn!(
                    lease_id = %fence.lease_id,
                    owner_id = %fence.owner_id,
                    generation = fence.generation,
                    error = %error,
                    "runtime lease renewal failed"
                );
                return OwnedLeaseExit::RenewFailed;
            }
        }
    }
}

async fn sleep_until_or_forever(instant: Option<tokio::time::Instant>) {
    match instant {
        Some(instant) => tokio::time::sleep_until(instant).await,
        None => std::future::pending().await,
    }
}

async fn sleep_or_shutdown(duration: Duration, shutdown_token: &CancellationToken) {
    tokio::select! {
        biased;
        () = shutdown_token.cancelled() => {}
        () = tokio::time::sleep(duration) => {}
    }
}

fn duration_half(duration: Duration) -> Duration {
    Duration::from_secs_f64(duration.as_secs_f64() / 2.0)
}

fn duration_third(duration: Duration) -> Duration {
    Duration::from_secs_f64(duration.as_secs_f64() / 3.0)
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};
    use std::fmt;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use std::time::Duration;

    use chrono::{DateTime, Utc};
    use tokio::sync::Mutex;
    use tokio::time::Instant;
    use tokio_util::sync::CancellationToken;

    use super::{
        RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseConfig, RuntimeLeaseFence,
        RuntimeLeaseOwner, RuntimeLeaseStore, run_runtime_lease_supervisor,
        runtime_lease_expires_at,
    };
    use aster_forge_utils::id::RuntimeId;
    use aster_forge_utils::time::{Clock as _, LATEST_STORABLE, ManualClock};

    /// The wall-clock time every test store starts at.
    fn start() -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).expect("a valid time")
    }

    /// The runtime id of test node `digit` (`runtime-` and 32 copies of the hex digit).
    fn node(digit: char) -> RuntimeId {
        RuntimeId::parse(&format!("runtime-{}", digit.to_string().repeat(32)))
            .expect("a valid runtime id")
    }

    #[test]
    fn expires_at_is_held_at_the_latest_storable_time_on_absurd_ttl() {
        let now = start();

        // Beyond chrono::Duration's range: from_std fails.
        assert_eq!(
            runtime_lease_expires_at(now, Duration::from_secs(u64::MAX)),
            LATEST_STORABLE
        );
        // Inside chrono::Duration's range but beyond DateTime's representable range:
        // held, not a panic inside chrono's Add impl.
        assert_eq!(
            runtime_lease_expires_at(now, Duration::from_secs(10_u64.pow(15))),
            LATEST_STORABLE
        );
        // Representable but past the latest storable time: held at it.
        assert_eq!(
            runtime_lease_expires_at(LATEST_STORABLE, Duration::from_micros(1)),
            LATEST_STORABLE
        );
        // One microsecond before it still adds exactly, to the boundary itself.
        assert_eq!(
            runtime_lease_expires_at(
                LATEST_STORABLE - chrono::Duration::microseconds(1),
                Duration::from_micros(1)
            ),
            LATEST_STORABLE
        );

        // Normal TTLs add exactly; a sub-microsecond remainder rounds up, so a positive TTL
        // never expires at the reading itself.
        assert_eq!(
            runtime_lease_expires_at(now, Duration::from_mins(1)),
            now + chrono::Duration::seconds(60)
        );
        assert_eq!(runtime_lease_expires_at(now, Duration::ZERO), now);
        for ttl in [Duration::from_nanos(1), Duration::from_micros(1)] {
            assert_eq!(
                runtime_lease_expires_at(now, ttl),
                now + chrono::Duration::microseconds(1),
                "{ttl:?}"
            );
        }
        assert_eq!(
            runtime_lease_expires_at(now, Duration::from_nanos(1_001)),
            now + chrono::Duration::microseconds(2)
        );
    }

    #[test]
    fn safety_margin_defaults_to_a_fifth_of_the_ttl_and_stays_behind_the_renewal_tick() {
        let base = RuntimeLeaseConfig::new("test.background", node('a'))
            .ttl(Duration::from_secs(30))
            .renew_interval(Duration::from_secs(10));
        assert_eq!(base.effective_safety_margin(), Duration::from_secs(6));
        assert_eq!(
            base.clone()
                .safety_margin(Duration::from_secs(3))
                .effective_safety_margin(),
            Duration::from_secs(3)
        );
        // A margin reaching the renewal tick (30s - 10s) would expire a healthy
        // leader before it renews; it is reduced to half the gap.
        for margin in [Duration::from_secs(20), Duration::from_secs(25)] {
            assert_eq!(
                base.clone().safety_margin(margin).effective_safety_margin(),
                Duration::from_secs(10)
            );
        }
        // Just below the gap would leave a renewal almost no time to complete
        // before the deadline it must beat: anything above half the gap is
        // capped there, half the gap and below is kept.
        let tick = Duration::from_nanos(1);
        for margin in [
            Duration::from_secs(20).saturating_sub(tick),
            Duration::from_secs(15),
            Duration::from_secs(10) + tick,
            Duration::from_secs(10),
        ] {
            assert_eq!(
                base.clone().safety_margin(margin).effective_safety_margin(),
                Duration::from_secs(10),
                "{margin:?}"
            );
        }
        assert_eq!(
            base.clone()
                .safety_margin(Duration::from_secs(10).saturating_sub(tick))
                .effective_safety_margin(),
            Duration::from_secs(10).saturating_sub(tick)
        );
        // Zero TTL falls back to the 30s default before the margin is derived.
        assert_eq!(
            RuntimeLeaseConfig::new("test.background", node('a'))
                .ttl(Duration::ZERO)
                .effective_safety_margin(),
            Duration::from_secs(6)
        );
    }

    #[test]
    fn local_deadline_saturates_instead_of_panicking_on_absurd_ttl() {
        let config = RuntimeLeaseConfig::new("test.background", node('a'))
            .ttl(Duration::from_secs(u64::MAX));
        assert_eq!(config.local_deadline(Instant::now()), None);
    }

    #[derive(Debug, Clone)]
    struct TestLeaseError;
    impl fmt::Display for TestLeaseError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("test lease error")
        }
    }

    #[derive(Debug, Clone)]
    struct TestLeaseRow {
        owner_id: RuntimeId,
        expires_at: DateTime<Utc>,
        generation: i64,
        /// Set by release; renewals of a released row fail, like the DB marker.
        released: bool,
    }

    /// Scripted behavior for the next renewal call.
    enum RenewStep {
        Return(Result<bool, TestLeaseError>),
        /// Waits on the (paused) runtime clock, then renews normally.
        Delay(Duration),
        /// Never returns, like a renewal blocked on a locked database.
        Stall,
        /// Blocks the thread (real time) and then renews in the same poll, so
        /// the renewal resolves after the deadline elapsed but before its
        /// timer could fire.
        BlockThread(Duration),
    }

    struct TestLeaseStore {
        /// The store's own clock, as a `RuntimeLeaseDbStore` has the `ForgeReady`'s.
        clock: ManualClock,
        rows: Mutex<HashMap<String, TestLeaseRow>>,
        renew_steps: Mutex<VecDeque<RenewStep>>,
        /// Paused-clock delay before each scripted acquisition is applied.
        acquire_delays: Mutex<VecDeque<Duration>>,
        renewals: AtomicUsize,
        /// Renewals that blocked their thread and then succeeded in the store.
        blocked_successes: AtomicUsize,
        releases: Mutex<Vec<RuntimeLeaseFence>>,
    }

    impl Default for TestLeaseStore {
        fn default() -> Self {
            Self {
                clock: ManualClock::new(start()),
                rows: Mutex::default(),
                renew_steps: Mutex::default(),
                acquire_delays: Mutex::default(),
                renewals: AtomicUsize::default(),
                blocked_successes: AtomicUsize::default(),
                releases: Mutex::default(),
            }
        }
    }

    impl TestLeaseStore {
        async fn hold(&self, lease_id: &str, owner_id: &RuntimeId, expires_at: DateTime<Utc>) {
            self.rows.lock().await.insert(
                lease_id.to_string(),
                TestLeaseRow {
                    owner_id: owner_id.clone(),
                    expires_at,
                    generation: 1,
                    released: false,
                },
            );
        }

        async fn script_renewals(&self, steps: impl IntoIterator<Item = RenewStep>) {
            self.renew_steps.lock().await.extend(steps);
        }
    }

    #[async_trait::async_trait]
    impl RuntimeLeaseStore for Arc<TestLeaseStore> {
        type Error = TestLeaseError;

        async fn try_acquire(
            &self,
            claim: RuntimeLeaseClaim<'_>,
        ) -> Result<RuntimeLeaseAcquire, Self::Error> {
            let delay = self.acquire_delays.lock().await.pop_front();
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            let now = self.clock.now();
            let mut rows = self.rows.lock().await;
            let previous = rows.get(claim.lease_id).cloned();
            match previous {
                Some(row)
                    if row.owner_id != *claim.owner_id && !row.released && row.expires_at > now =>
                {
                    Ok(RuntimeLeaseAcquire::Standby {
                        owner: Some(RuntimeLeaseOwner {
                            owner_id: row.owner_id.to_string(),
                            generation: row.generation,
                            expires_at: row.expires_at,
                        }),
                    })
                }
                previous => {
                    let generation = previous.map_or(1, |row| row.generation + 1);
                    rows.insert(
                        claim.lease_id.to_string(),
                        TestLeaseRow {
                            owner_id: claim.owner_id.clone(),
                            expires_at: runtime_lease_expires_at(now, claim.ttl),
                            generation,
                            released: false,
                        },
                    );
                    Ok(RuntimeLeaseAcquire::Acquired { generation })
                }
            }
        }

        async fn renew(
            &self,
            fence: &RuntimeLeaseFence,
            ttl: Duration,
        ) -> Result<bool, Self::Error> {
            self.renewals.fetch_add(1, Ordering::SeqCst);
            let step = self.renew_steps.lock().await.pop_front();
            let blocked = matches!(step, Some(RenewStep::BlockThread(_)));
            match step {
                Some(RenewStep::Return(result)) => return result,
                Some(RenewStep::Delay(delay)) => tokio::time::sleep(delay).await,
                Some(RenewStep::Stall) => std::future::pending::<()>().await,
                Some(RenewStep::BlockThread(duration)) => std::thread::sleep(duration),
                None => {}
            }

            let mut rows = self.rows.lock().await;
            match rows.get_mut(&fence.lease_id) {
                Some(row)
                    if row.owner_id == fence.owner_id
                        && row.generation == fence.generation
                        && !row.released =>
                {
                    row.expires_at = runtime_lease_expires_at(self.clock.now(), ttl);
                    if blocked {
                        self.blocked_successes.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(true)
                }
                _ => Ok(false),
            }
        }

        async fn release(&self, fence: &RuntimeLeaseFence) -> Result<(), Self::Error> {
            let mut rows = self.rows.lock().await;
            if let Some(row) = rows.get_mut(&fence.lease_id)
                && row.owner_id == fence.owner_id
                && row.generation == fence.generation
            {
                row.expires_at = DateTime::UNIX_EPOCH;
                row.released = true;
                self.releases.lock().await.push(fence.clone());
            }
            Ok(())
        }
    }

    /// Records every workload start (its fence) and the instant its token was cancelled.
    #[derive(Clone, Default)]
    struct WorkloadLog {
        starts: Arc<std::sync::Mutex<Vec<RuntimeLeaseFence>>>,
        cancelled_at: Arc<std::sync::Mutex<Vec<Instant>>>,
        stops: Arc<AtomicUsize>,
    }

    impl WorkloadLog {
        fn start(&self, token: CancellationToken, fence: RuntimeLeaseFence) {
            self.starts.lock().unwrap().push(fence);
            let cancelled_at = self.cancelled_at.clone();
            tokio::spawn(async move {
                token.cancelled().await;
                cancelled_at.lock().unwrap().push(Instant::now());
            });
        }

        fn generations(&self) -> Vec<i64> {
            self.starts
                .lock()
                .unwrap()
                .iter()
                .map(|fence| fence.generation)
                .collect()
        }

        fn cancelled_at(&self) -> Vec<Instant> {
            self.cancelled_at.lock().unwrap().clone()
        }
    }

    fn spawn_supervisor(
        store: Arc<TestLeaseStore>,
        config: RuntimeLeaseConfig,
        shutdown: CancellationToken,
        log: WorkloadLog,
    ) -> tokio::task::JoinHandle<()> {
        let stops = log.stops.clone();
        tokio::spawn(run_runtime_lease_supervisor(
            store,
            config,
            shutdown,
            move |token, fence| log.start(token, fence),
            move |()| {
                stops.fetch_add(1, Ordering::SeqCst);
                async {}
            },
        ))
    }

    /// TTL 30s, renewal every 10s, default margin 6s: local deadline 24s after each send.
    fn deadline_config() -> RuntimeLeaseConfig {
        RuntimeLeaseConfig::new("test.background", node('a'))
            .ttl(Duration::from_secs(30))
            .renew_interval(Duration::from_secs(10))
            .standby_retry_interval(Duration::from_hours(1))
    }

    const DEADLINE: Duration = Duration::from_secs(24);
    const TICK: Duration = Duration::from_millis(1);

    /// Lets spawned tasks observe everything due at the current paused instant.
    async fn settle() {
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn supervisor_starts_workload_after_acquire_and_releases_on_shutdown() {
        let store = Arc::new(TestLeaseStore::default());
        let log = WorkloadLog::default();
        let shutdown = CancellationToken::new();
        let handle = spawn_supervisor(
            store.clone(),
            deadline_config(),
            shutdown.clone(),
            log.clone(),
        );

        tokio::time::sleep(Duration::from_secs(35)).await;
        shutdown.cancel();
        handle.await.expect("supervisor should join");

        assert_eq!(log.generations(), vec![1]);
        assert_eq!(log.stops.load(Ordering::SeqCst), 1);
        assert_eq!(store.renewals.load(Ordering::SeqCst), 3);
        let releases = store.releases.lock().await;
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].generation, 1);
        // Release makes the row acquirable but keeps its generation.
        assert_eq!(store.rows.lock().await["test.background"].generation, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn supervisor_stays_standby_when_another_owner_holds_the_lease() {
        let store = Arc::new(TestLeaseStore::default());
        store
            .hold(
                "test.background",
                &node('b'),
                start() + chrono::Duration::seconds(60),
            )
            .await;
        let log = WorkloadLog::default();
        let shutdown = CancellationToken::new();
        let handle = spawn_supervisor(
            store,
            deadline_config().standby_retry_interval(Duration::from_secs(5)),
            shutdown.clone(),
            log.clone(),
        );

        tokio::time::sleep(Duration::from_secs(20)).await;
        shutdown.cancel();
        handle.await.expect("supervisor should join");

        assert_eq!(log.generations(), Vec::<i64>::new());
    }

    #[tokio::test(start_paused = true)]
    async fn supervisor_stops_workload_when_renewal_loses_ownership() {
        let store = Arc::new(TestLeaseStore::default());
        store.script_renewals([RenewStep::Return(Ok(false))]).await;
        let log = WorkloadLog::default();
        let shutdown = CancellationToken::new();
        let started = Instant::now();
        let handle = spawn_supervisor(
            store.clone(),
            deadline_config(),
            shutdown.clone(),
            log.clone(),
        );

        tokio::time::sleep(Duration::from_secs(11)).await;
        settle().await;
        assert_eq!(log.cancelled_at(), vec![started + Duration::from_secs(10)]);
        assert_eq!(log.stops.load(Ordering::SeqCst), 1);
        shutdown.cancel();
        handle.await.expect("supervisor should join");
        // Losing ownership never releases that acquisition; the supervisor
        // reacquired (generation 2) and only that one is released on shutdown.
        assert_eq!(log.generations(), vec![1, 2]);
        let released: Vec<i64> = store
            .releases
            .lock()
            .await
            .iter()
            .map(|fence| fence.generation)
            .collect();
        assert_eq!(released, vec![2]);
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_renewal_stops_new_work_exactly_at_the_local_deadline() {
        let store = Arc::new(TestLeaseStore::default());
        store.script_renewals([RenewStep::Stall]).await;
        let log = WorkloadLog::default();
        let shutdown = CancellationToken::new();
        let started = Instant::now();
        let handle = spawn_supervisor(
            store.clone(),
            deadline_config(),
            shutdown.clone(),
            log.clone(),
        );

        tokio::time::sleep_until(started + DEADLINE - TICK).await;
        settle().await;
        assert_eq!(
            store.renewals.load(Ordering::SeqCst),
            1,
            "renewal is in flight"
        );
        assert!(
            log.cancelled_at().is_empty(),
            "one tick before the deadline"
        );
        assert_eq!(log.stops.load(Ordering::SeqCst), 0);

        tokio::time::sleep_until(started + DEADLINE).await;
        settle().await;
        assert_eq!(log.cancelled_at(), vec![started + DEADLINE]);
        assert_eq!(log.stops.load(Ordering::SeqCst), 1);

        // One tick after the deadline nothing more happens: the old workload is
        // stopped exactly once and the stalled renewal is never awaited again.
        tokio::time::sleep_until(started + DEADLINE + TICK).await;
        settle().await;
        assert_eq!(log.cancelled_at(), vec![started + DEADLINE]);
        assert_eq!(log.stops.load(Ordering::SeqCst), 1);
        assert_eq!(store.renewals.load(Ordering::SeqCst), 1);

        // Back in the acquire loop the same owner reacquires its own row,
        // which is a new acquisition with a new generation and a new workload.
        assert_eq!(log.generations(), vec![1, 2]);
        shutdown.cancel();
        handle.await.expect("supervisor should join");
    }

    #[tokio::test(start_paused = true)]
    async fn successful_renewal_moves_the_deadline_from_the_renewal_send_time() {
        let store = Arc::new(TestLeaseStore::default());
        // Sent at 10s, answered at 15s; the next renewal (25s) stalls.
        store
            .script_renewals([RenewStep::Delay(Duration::from_secs(5)), RenewStep::Stall])
            .await;
        let log = WorkloadLog::default();
        let shutdown = CancellationToken::new();
        let started = Instant::now();
        let handle = spawn_supervisor(
            store.clone(),
            deadline_config(),
            shutdown.clone(),
            log.clone(),
        );

        let renewed_deadline = started + Duration::from_secs(10) + DEADLINE;
        tokio::time::sleep_until(renewed_deadline - TICK).await;
        settle().await;
        assert!(
            log.cancelled_at().is_empty(),
            "renewal extended past the first deadline"
        );
        assert_eq!(store.renewals.load(Ordering::SeqCst), 2);

        tokio::time::sleep_until(renewed_deadline).await;
        settle().await;
        assert_eq!(
            log.cancelled_at(),
            vec![renewed_deadline],
            "deadline counts from when the renewal was sent, not when it returned"
        );
        shutdown.cancel();
        handle.await.expect("supervisor should join");
    }

    /// Renew interval at or above the TTL is clamped to TTL/2 (5s for a 10s
    /// TTL) and the default margin is TTL/5 (2s), so the deadline is 8s.
    fn clamped_config() -> RuntimeLeaseConfig {
        RuntimeLeaseConfig::new("test.background", node('a'))
            .ttl(Duration::from_secs(10))
            .renew_interval(Duration::from_secs(20))
            .standby_retry_interval(Duration::from_hours(1))
    }

    #[tokio::test(start_paused = true)]
    async fn clamped_renew_interval_still_renews_before_the_deadline() {
        let store = Arc::new(TestLeaseStore::default());
        let log = WorkloadLog::default();
        let shutdown = CancellationToken::new();
        let started = Instant::now();
        let handle = spawn_supervisor(
            store.clone(),
            clamped_config(),
            shutdown.clone(),
            log.clone(),
        );

        tokio::time::sleep_until(started + Duration::from_mins(1)).await;
        settle().await;
        assert_eq!(log.cancelled_at(), Vec::<Instant>::new());
        assert_eq!(
            store.renewals.load(Ordering::SeqCst),
            12,
            "one renewal every 5s"
        );
        assert_eq!(log.generations(), vec![1]);
        shutdown.cancel();
        handle.await.expect("supervisor should join");
    }

    #[tokio::test(start_paused = true)]
    async fn clamped_renew_interval_deadline_is_enforced_at_ttl_minus_margin() {
        let store = Arc::new(TestLeaseStore::default());
        store.script_renewals([RenewStep::Stall]).await;
        let log = WorkloadLog::default();
        let shutdown = CancellationToken::new();
        let started = Instant::now();
        let handle = spawn_supervisor(
            store.clone(),
            clamped_config(),
            shutdown.clone(),
            log.clone(),
        );
        let deadline = started + Duration::from_secs(8);

        tokio::time::sleep_until(deadline - TICK).await;
        settle().await;
        assert_eq!(log.cancelled_at(), Vec::<Instant>::new());
        tokio::time::sleep_until(deadline + TICK).await;
        settle().await;
        assert_eq!(log.cancelled_at(), vec![deadline]);
        shutdown.cancel();
        handle.await.expect("supervisor should join");
    }

    #[tokio::test(start_paused = true)]
    async fn slow_renewals_are_scheduled_from_the_previous_send() {
        let store = Arc::new(TestLeaseStore::default());
        // Every renewal takes 8s. Sent at 10s, 20s, 30s, ... each one lands
        // before the deadline it has to beat (send + 24s); scheduling from
        // the reply (18s, 36s) would let the second one miss 34s.
        store
            .script_renewals((0..20).map(|_| RenewStep::Delay(Duration::from_secs(8))))
            .await;
        let log = WorkloadLog::default();
        let shutdown = CancellationToken::new();
        let started = Instant::now();
        let handle = spawn_supervisor(
            store.clone(),
            deadline_config(),
            shutdown.clone(),
            log.clone(),
        );

        tokio::time::sleep_until(started + Duration::from_secs(105)).await;
        settle().await;
        assert_eq!(log.cancelled_at(), Vec::<Instant>::new());
        assert_eq!(
            store.renewals.load(Ordering::SeqCst),
            10,
            "sent at 10s, 20s, ..., 100s"
        );
        assert_eq!(log.generations(), vec![1]);
        shutdown.cancel();
        handle.await.expect("supervisor should join");
    }

    #[tokio::test(start_paused = true)]
    async fn acquisition_returning_at_or_after_its_deadline_starts_no_workload() {
        let standby = Duration::from_secs(5);
        for (delay, started_now, released) in [
            (DEADLINE.saturating_sub(TICK), vec![1], vec![]),
            (DEADLINE, vec![], vec![1]),
            (DEADLINE + TICK, vec![], vec![1]),
        ] {
            let store = Arc::new(TestLeaseStore::default());
            store.acquire_delays.lock().await.push_back(delay);
            let log = WorkloadLog::default();
            let shutdown = CancellationToken::new();
            let started = Instant::now();
            let handle = spawn_supervisor(
                store.clone(),
                deadline_config().standby_retry_interval(standby),
                shutdown.clone(),
                log.clone(),
            );

            // Sample at the reply instant, before a started workload's own
            // deadline could fire.
            tokio::time::sleep_until(started + delay).await;
            settle().await;
            assert_eq!(
                log.generations(),
                started_now,
                "acquire answered after {delay:?}"
            );
            let released_now: Vec<i64> = store
                .releases
                .lock()
                .await
                .iter()
                .map(|fence| fence.generation)
                .collect();
            assert_eq!(released_now, released, "a late acquisition is released");
            if started_now.is_empty() {
                // It backs off like a standby, then acquires on time.
                tokio::time::sleep_until(started + delay + standby - TICK).await;
                settle().await;
                assert!(
                    log.generations().is_empty(),
                    "no retry before the standby interval"
                );
                tokio::time::sleep_until(started + delay + standby).await;
                settle().await;
                assert_eq!(log.generations(), vec![2]);
            }
            shutdown.cancel();
            handle.await.expect("supervisor should join");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn persistently_late_acquisitions_release_each_time_and_never_start_work() {
        let store = Arc::new(TestLeaseStore::default());
        store
            .acquire_delays
            .lock()
            .await
            .extend((0..10).map(|_| Duration::from_secs(25)));
        let log = WorkloadLog::default();
        let shutdown = CancellationToken::new();
        let started = Instant::now();
        let handle = spawn_supervisor(
            store.clone(),
            deadline_config().standby_retry_interval(Duration::from_secs(5)),
            shutdown.clone(),
            log.clone(),
        );

        // Attempts reply at 25s, 55s and 85s (25s each, 5s back-off between).
        tokio::time::sleep_until(started + Duration::from_secs(89)).await;
        settle().await;
        assert_eq!(log.generations(), Vec::<i64>::new());
        let released: Vec<i64> = store
            .releases
            .lock()
            .await
            .iter()
            .map(|fence| fence.generation)
            .collect();
        assert_eq!(
            released,
            vec![1, 2, 3],
            "every late acquisition is given back"
        );
        // Released, so a healthy standby can take the lease in between.
        assert!(store.rows.lock().await["test.background"].released);
        shutdown.cancel();
        handle.await.expect("supervisor should join");
    }

    /// Real clock on purpose: every renewal blocks its thread past the
    /// deadline and then succeeds in the same poll, before the deadline timer
    /// can fire. Pausing the clock cannot produce that interleaving, because
    /// advancing it yields and fires the timer first. Robust to CI pauses:
    /// if a pause lets the deadline win instead, the next generation's
    /// renewal exercises the same path, and the assertions only count what
    /// the store and the supervisor actually did.
    #[tokio::test]
    async fn a_renewal_resolving_after_the_deadline_does_not_extend_it() {
        // TTL 2s: renew every 1s, margin 400ms, deadline 1.6s after each send.
        let config = RuntimeLeaseConfig::new("test.background", node('a'))
            .ttl(Duration::from_secs(2))
            .standby_retry_interval(Duration::from_hours(1));
        let store = Arc::new(TestLeaseStore::default());
        // Every renewal answers 1s after it is sent, 400ms past its deadline.
        store
            .script_renewals((0..20).map(|_| RenewStep::BlockThread(Duration::from_secs(1))))
            .await;
        let log = WorkloadLog::default();
        let shutdown = CancellationToken::new();
        let handle = spawn_supervisor(store.clone(), config, shutdown.clone(), log.clone());

        tokio::time::sleep(Duration::from_millis(4500)).await;
        settle().await;
        shutdown.cancel();
        handle.await.expect("supervisor should join");

        let late_successes = store.blocked_successes.load(Ordering::SeqCst);
        assert!(
            late_successes >= 1,
            "at least one renewal succeeded in the store after its deadline"
        );
        // Every late success stopped its workload; none kept it running.
        assert!(
            log.cancelled_at().len() >= late_successes,
            "{} late successes, {} stops",
            late_successes,
            log.cancelled_at().len()
        );
        assert!(
            log.generations().len() >= 2,
            "each stop is followed by a new acquisition"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_during_an_acquisition_releases_it_without_starting_work() {
        let store = Arc::new(TestLeaseStore::default());
        store
            .acquire_delays
            .lock()
            .await
            .push_back(Duration::from_secs(5));
        let log = WorkloadLog::default();
        let shutdown = CancellationToken::new();
        let started = Instant::now();
        let handle = spawn_supervisor(
            store.clone(),
            deadline_config(),
            shutdown.clone(),
            log.clone(),
        );

        tokio::time::sleep_until(started + Duration::from_secs(2)).await;
        shutdown.cancel();
        handle.await.expect("supervisor should join");
        assert_eq!(Instant::now(), started + Duration::from_secs(5));
        assert!(log.generations().is_empty(), "no workload after shutdown");
        let released: Vec<i64> = store
            .releases
            .lock()
            .await
            .iter()
            .map(|fence| fence.generation)
            .collect();
        assert_eq!(released, vec![1], "the late acquisition is released");
    }

    #[tokio::test(start_paused = true)]
    async fn sub_second_ttl_renews_before_its_deadline() {
        // TTL 500ms with the default 10s interval: renew every 250ms, margin
        // 100ms, deadline 400ms after each send.
        let config = RuntimeLeaseConfig::new("test.background", node('a'))
            .ttl(Duration::from_millis(500))
            .standby_retry_interval(Duration::from_hours(1));
        assert_eq!(
            config.effective_renew_interval(),
            Duration::from_millis(250)
        );
        assert_eq!(config.effective_safety_margin(), Duration::from_millis(100));
        let store = Arc::new(TestLeaseStore::default());
        let log = WorkloadLog::default();
        let shutdown = CancellationToken::new();
        let started = Instant::now();
        let handle = spawn_supervisor(store.clone(), config, shutdown.clone(), log.clone());

        tokio::time::sleep_until(started + Duration::from_secs(10)).await;
        settle().await;
        assert!(
            log.cancelled_at().is_empty(),
            "the workload is never restarted"
        );
        assert_eq!(log.generations(), vec![1]);
        assert_eq!(store.renewals.load(Ordering::SeqCst), 40);
        shutdown.cancel();
        handle.await.expect("supervisor should join");
    }

    #[test]
    fn explicit_renew_interval_near_the_ttl_is_replaced_by_half_the_ttl() {
        let base =
            RuntimeLeaseConfig::new("test.background", node('a')).ttl(Duration::from_secs(30));
        let tick = Duration::from_nanos(1);
        let three_quarters = Duration::from_millis(22_500);
        assert_eq!(
            base.clone()
                .renew_interval(Duration::from_secs(10))
                .effective_renew_interval(),
            Duration::from_secs(10),
            "the default shape is untouched"
        );
        assert_eq!(
            base.clone()
                .renew_interval(three_quarters)
                .effective_renew_interval(),
            three_quarters
        );
        for interval in [
            three_quarters + tick,
            Duration::from_micros(29_999_800),
            Duration::from_secs(30),
            Duration::from_mins(1),
        ] {
            let config = base.clone().renew_interval(interval);
            assert_eq!(
                config.effective_renew_interval(),
                Duration::from_secs(15),
                "{interval:?}"
            );
            // At least 3.75s between an on-schedule renewal and its deadline.
            assert!(
                config
                    .effective_ttl()
                    .saturating_sub(config.effective_safety_margin())
                    >= config.effective_renew_interval() + Duration::from_millis(3750)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_during_a_deadline_stop_still_releases_the_lease() {
        let store = Arc::new(TestLeaseStore::default());
        store.script_renewals([RenewStep::Stall]).await;
        let started_at = Instant::now();
        let shutdown = CancellationToken::new();
        let handle = tokio::spawn(run_runtime_lease_supervisor(
            store.clone(),
            deadline_config(),
            shutdown.clone(),
            |_token, _fence| {},
            // Stopping the workload takes 2s, so shutdown arrives mid-stop.
            |()| tokio::time::sleep(Duration::from_secs(2)),
        ));

        tokio::time::sleep_until(started_at + DEADLINE + Duration::from_secs(1)).await;
        shutdown.cancel();
        handle.await.expect("supervisor should join");
        let released: Vec<i64> = store
            .releases
            .lock()
            .await
            .iter()
            .map(|fence| fence.generation)
            .collect();
        assert_eq!(
            released,
            vec![1],
            "the deadline-stopped lease is released on shutdown"
        );
    }

    #[tokio::test]
    async fn test_store_hands_over_a_released_lease_whatever_the_claimant_clock() {
        fn claim(owner: &RuntimeId) -> RuntimeLeaseClaim<'_> {
            RuntimeLeaseClaim {
                lease_id: "test.background",
                owner_id: owner,
                ttl: Duration::from_secs(30),
            }
        }
        let store = Arc::new(TestLeaseStore::default());
        let (node_a, node_b) = (node('a'), node('b'));
        let acquired = store.try_acquire(claim(&node_a)).await.expect("acquire");
        assert_eq!(acquired, RuntimeLeaseAcquire::Acquired { generation: 1 });
        let fence_a = RuntimeLeaseFence {
            lease_id: "test.background".to_string(),
            owner_id: node_a.clone(),
            generation: 1,
        };
        store.release(&fence_a).await.expect("release");
        // The clock steps back 1s: the released lease is still free for B.
        store.clock.advance(chrono::Duration::seconds(-1));
        assert_eq!(
            store.try_acquire(claim(&node_b)).await.expect("acquire"),
            RuntimeLeaseAcquire::Acquired { generation: 2 }
        );
        assert!(
            !store
                .renew(&fence_a, Duration::from_secs(30))
                .await
                .expect("renew"),
            "A's late renewal cannot revive the lease"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn healthy_renewals_never_reach_the_deadline() {
        let store = Arc::new(TestLeaseStore::default());
        let log = WorkloadLog::default();
        let shutdown = CancellationToken::new();
        let handle = spawn_supervisor(
            store.clone(),
            deadline_config(),
            shutdown.clone(),
            log.clone(),
        );

        tokio::time::sleep(Duration::from_mins(5)).await;
        settle().await;
        assert_eq!(log.cancelled_at(), Vec::<Instant>::new());
        assert_eq!(
            log.generations(),
            vec![1],
            "renewal never changes the generation"
        );
        assert_eq!(store.rows.lock().await["test.background"].generation, 1);
        shutdown.cancel();
        handle.await.expect("supervisor should join");
    }

    #[tokio::test(start_paused = true)]
    async fn renewal_answering_after_the_deadline_does_not_resume_the_old_workload() {
        let store = Arc::new(TestLeaseStore::default());
        // Sent at 10s, would succeed at 30s, after the 24s deadline.
        store
            .script_renewals([RenewStep::Delay(Duration::from_secs(20))])
            .await;
        let log = WorkloadLog::default();
        let shutdown = CancellationToken::new();
        let started = Instant::now();
        let handle = spawn_supervisor(
            store.clone(),
            deadline_config(),
            shutdown.clone(),
            log.clone(),
        );

        tokio::time::sleep_until(started + Duration::from_secs(31)).await;
        settle().await;
        assert_eq!(log.cancelled_at(), vec![started + DEADLINE]);
        assert_eq!(log.stops.load(Ordering::SeqCst), 1);
        // The only workload after the deadline belongs to a new acquisition.
        assert_eq!(log.generations(), vec![1, 2]);
        shutdown.cancel();
        handle.await.expect("supervisor should join");
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_during_a_stalled_renewal_stops_and_releases_without_waiting() {
        let store = Arc::new(TestLeaseStore::default());
        store.script_renewals([RenewStep::Stall]).await;
        let log = WorkloadLog::default();
        let shutdown = CancellationToken::new();
        let started = Instant::now();
        let handle = spawn_supervisor(
            store.clone(),
            deadline_config(),
            shutdown.clone(),
            log.clone(),
        );

        tokio::time::sleep_until(started + Duration::from_secs(12)).await;
        shutdown.cancel();
        handle.await.expect("supervisor should join");
        assert_eq!(Instant::now(), started + Duration::from_secs(12));
        assert_eq!(log.stops.load(Ordering::SeqCst), 1);
        assert_eq!(store.releases.lock().await.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn takeover_after_a_stalled_leader_gets_the_next_generation() {
        let store = Arc::new(TestLeaseStore::default());
        store.script_renewals([RenewStep::Stall]).await;
        let leader = WorkloadLog::default();
        let shutdown_a = CancellationToken::new();
        let started = Instant::now();
        let handle_a = spawn_supervisor(
            store.clone(),
            deadline_config(),
            shutdown_a.clone(),
            leader.clone(),
        );
        tokio::time::sleep_until(started + DEADLINE).await;
        settle().await;
        shutdown_a.cancel();
        handle_a.await.expect("leader should join");

        // Simulate wall-clock expiry of A's row, then let B take over.
        store
            .rows
            .lock()
            .await
            .get_mut("test.background")
            .unwrap()
            .expires_at = start() - chrono::Duration::seconds(1);
        let follower = WorkloadLog::default();
        let shutdown_b = CancellationToken::new();
        let handle_b = spawn_supervisor(
            store.clone(),
            RuntimeLeaseConfig::new("test.background", node('b')),
            shutdown_b.clone(),
            follower.clone(),
        );
        settle().await;
        let leader_last = *leader.generations().last().unwrap();
        assert_eq!(follower.generations(), vec![leader_last + 1]);
        shutdown_b.cancel();
        handle_b.await.expect("follower should join");
    }
}
