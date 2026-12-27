//! Runtime lease supervision for multi-instance services.

#[cfg(any(feature = "store", test))]
use std::future::Future;
#[cfg(any(feature = "store", test))]
use std::panic::AssertUnwindSafe;
use std::time::Duration;

#[cfg(any(feature = "store", test))]
use futures::FutureExt as _;

#[cfg(any(feature = "store", test))]
use aster_forge_logging::{FailureEdge, Instrument as _};
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::LATEST_STORABLE;
use chrono::{DateTime, Utc};
#[cfg(any(feature = "store", test))]
use tokio_util::sync::CancellationToken;

/// Minimum lease TTL used when a caller provides a zero duration.
pub const DEFAULT_RUNTIME_LEASE_TTL: Duration = Duration::from_secs(30);
/// Minimum retry interval used when a caller provides a zero duration.
pub const DEFAULT_RUNTIME_LEASE_RETRY_INTERVAL: Duration = Duration::from_secs(5);
/// Divisor of the TTL used as the default local-deadline safety margin (one fifth).
#[cfg(any(feature = "store", test))]
const DEFAULT_SAFETY_MARGIN_DIVISOR: u32 = 5;
/// Longest wait before retrying a failed renewal: half the renewal tick, capped at this.
#[cfg(any(feature = "store", test))]
const RENEW_RETRY_CAP: Duration = Duration::from_secs(1);

/// Runtime lease settings for one singleton worker group: built with [`Self::new`] and the
/// chained setters, the one way to configure a lease (#640). A leased scheduled task group takes
/// one too (`aster_forge_tasks::LeasedScheduledRuntimeConfig::new`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeLeaseConfig {
    /// Stable lease key shared by all service instances.
    lease_id: ReverseDns,
    /// This process's runtime id.
    owner_id: RuntimeId,
    /// Time after which another owner may take over if renewals stop.
    ttl: Duration,
    /// Interval used by the current owner to renew the lease.
    renew_interval: Duration,
    /// Interval used by standby instances before attempting acquisition again.
    standby_retry_interval: Duration,
    /// Time subtracted from the TTL for the leader's local deadline; `None` is one fifth of the
    /// TTL.
    safety_margin: Option<Duration>,
}

impl RuntimeLeaseConfig {
    /// Runtime lease settings with conservative default intervals.
    ///
    /// `lease_id` is the stable lease key every service instance contends for: a reverse-DNS
    /// name under the product's namespace (`com.astercosm.drive.background-tasks`). Renaming it
    /// changes which row the instances contend for, so every instance must run the same
    /// release. `owner_id` is this process's runtime id ([`RuntimeId::generate`], once at
    /// startup): a fresh value on every start keeps an old stuck process and its restarted
    /// successor apart.
    #[must_use]
    pub const fn new(lease_id: ReverseDns, owner_id: RuntimeId) -> Self {
        Self {
            lease_id,
            owner_id,
            ttl: DEFAULT_RUNTIME_LEASE_TTL,
            renew_interval: Duration::from_secs(10),
            standby_retry_interval: DEFAULT_RUNTIME_LEASE_RETRY_INTERVAL,
            safety_margin: None,
        }
    }

    /// The lease key.
    #[must_use]
    pub const fn lease_id(&self) -> &ReverseDns {
        &self.lease_id
    }

    /// This process's runtime id, the lease's owner.
    #[must_use]
    pub const fn owner_id(&self) -> &RuntimeId {
        &self.owner_id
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

    /// Sets the time subtracted from the TTL for the leader's local deadline (default: one fifth
    /// of the TTL). It should cover clock skew between hosts plus the time the workload needs to
    /// stop starting work. It is capped at half of `TTL - renew interval`.
    #[must_use]
    pub const fn safety_margin(mut self, safety_margin: Duration) -> Self {
        self.safety_margin = Some(safety_margin);
        self
    }

    #[cfg(any(feature = "store", test))]
    fn effective_ttl(&self) -> Duration {
        if self.ttl.is_zero() {
            DEFAULT_RUNTIME_LEASE_TTL
        } else {
            self.ttl
        }
    }

    #[cfg(any(feature = "store", test))]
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
        #[expect(
            clippy::arithmetic_side_effects,
            reason = "a `Duration` divided by a nonzero constant cannot panic"
        )]
        let quarter = ttl / 4;
        if self.renew_interval > ttl.saturating_sub(quarter) {
            return duration_half(ttl).max(floor);
        }
        self.renew_interval
    }

    #[cfg(any(feature = "store", test))]
    fn effective_standby_retry_interval(&self) -> Duration {
        if self.standby_retry_interval.is_zero() {
            DEFAULT_RUNTIME_LEASE_RETRY_INTERVAL
        } else {
            self.standby_retry_interval
        }
    }

    #[cfg(any(feature = "store", test))]
    /// Margin actually subtracted from the TTL for the local deadline.
    ///
    /// Unset, it is one fifth of the TTL. The margin is capped at half of
    /// `TTL - renew interval`, so a renewal sent on schedule has at least that
    /// half of the gap to complete before the deadline it must beat; a margin
    /// just below the gap would otherwise leave it almost no time. A renewal
    /// sent late (because the previous one returned late) only has the time
    /// left until the old deadline.
    fn effective_safety_margin(&self) -> Duration {
        let ttl = self.effective_ttl();
        #[expect(
            clippy::arithmetic_side_effects,
            reason = "a `Duration` divided by a nonzero constant cannot panic"
        )]
        let default_margin = ttl / DEFAULT_SAFETY_MARGIN_DIVISOR;
        let margin = self.safety_margin.unwrap_or(default_margin);
        let renewal_gap = ttl.saturating_sub(self.effective_renew_interval());
        #[expect(
            clippy::arithmetic_side_effects,
            reason = "a `Duration` divided by a nonzero constant cannot panic"
        )]
        let half_gap = renewal_gap / 2;
        margin.min(half_gap)
    }

    #[cfg(any(feature = "store", test))]
    /// Wait between retries of a failed renewal: half the renewal tick, capped at one second.
    /// A short TTL retries before its shorter deadline; the default 10s tick retries every
    /// second. The next retry still races the local deadline.
    fn effective_renew_retry_interval(&self) -> Duration {
        duration_half(self.effective_renew_interval()).min(RENEW_RETRY_CAP)
    }

    #[cfg(any(feature = "store", test))]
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
/// A zero `ttl` returns `now`: the lease is immediately expired (`expires_at <= now`) and another
/// owner can take it over at the same reading. The supervisor never passes zero
/// ([`RuntimeLeaseConfig`] substitutes [`DEFAULT_RUNTIME_LEASE_TTL`]); direct store callers must
/// pass a positive TTL.
///
/// `RuntimeLeaseDbStore` dates an acquisition and a renewal with it, from its own reading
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
    /// Stable lease key shared by all service instances ([`RuntimeLeaseConfig::lease_id`]).
    pub lease_id: &'a ReverseDns,
    /// The claiming process's runtime id.
    pub owner_id: &'a RuntimeId,
    /// How long an acquisition lasts: the store stores
    /// [`runtime_lease_expires_at`]`(now, ttl)` for its own reading `now`. A zero TTL stores
    /// `now`, leaving a lease another owner can take over at once; pass a positive duration.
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
    /// Stable lease key shared by all service instances ([`RuntimeLeaseConfig::lease_id`]).
    pub lease_id: ReverseDns,
    /// The runtime id of the process that acquired the lease.
    pub owner_id: RuntimeId,
    /// Lease generation assigned to this acquisition (starts at 1).
    pub generation: i64,
}

/// The holder of a lease: which lease, who holds it, under which acquisition, until when.
///
/// Returned by a successful acquisition ([`RuntimeLeaseAcquire::Acquired`]), reported by a
/// standby acquisition (the process that holds the lease instead of the caller) and by
/// `RuntimeLeaseDbStore::current_holder` (feature `store`). [`Self::fence`] gives the fence of
/// the same acquisition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeLeaseOwner {
    /// Stable lease key shared by all service instances ([`RuntimeLeaseConfig::lease_id`]).
    pub lease_id: ReverseDns,
    /// The runtime id of the process that holds the lease.
    pub owner_id: RuntimeId,
    /// Generation of that owner's acquisition (its fence's generation).
    pub generation: i64,
    /// Current expiry timestamp for that owner.
    pub expires_at: DateTime<Utc>,
}

impl RuntimeLeaseOwner {
    /// The fence of this acquisition: the lease id, owner id and generation that
    /// `RuntimeLeaseDbStore::renew`, `release` and `check_fence_in` match (#988).
    #[must_use]
    pub fn fence(&self) -> RuntimeLeaseFence {
        RuntimeLeaseFence {
            lease_id: self.lease_id.clone(),
            owner_id: self.owner_id.clone(),
            generation: self.generation,
        }
    }
}

/// Whether a fenced write (one matched by lease id, owner id and generation) applied, or found
/// the fence moved on: the lease was released, taken over, or is held by a newer generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "a fenced-out renewal means the lease is lost"]
pub enum FencedWrite {
    /// The write matched the fence and took effect.
    Applied,
    /// The fence no longer matches; nothing was written.
    Fenced,
}

/// Result of one acquisition attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeLeaseAcquire {
    /// The caller owns the lease and may start the singleton worker group.
    Acquired {
        /// The ownership the store recorded: the lease, the claiming runtime id, the generation
        /// assigned (strictly greater than any generation previously assigned for the same
        /// lease) and the stored expiry (`runtime_lease_expires_at` of the store's reading and
        /// the TTL). [`RuntimeLeaseOwner::fence`] gives the fence of this acquisition (#988).
        owner: RuntimeLeaseOwner,
    },
    /// Another owner still holds the lease.
    Standby {
        /// Current owner details when available: `None` only for a row copied from the legacy
        /// `runtime_leases` table by `legacy::import` whose `owner_id` is not a runtime id.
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

#[cfg(any(feature = "store", test))]
/// The store the supervisor drives: `RuntimeLeaseDbStore` in production, doubles in this crate's
/// tests (#640: crate-private, the public supervisor takes the database store).
///
/// The store reads the current time from its own clock when it serves a call; callers pass no
/// time. The supervisor itself reads no wall clock: its deadlines are monotonic.
#[async_trait::async_trait]
pub(crate) trait RuntimeLeaseStore: Send + Sync + 'static {
    /// Store error type.
    type Error: std::error::Error + Send + Sync + 'static;

    /// Attempts to acquire the lease for the caller.
    ///
    /// Another owner's lease is taken over only once it has expired at the store's reading
    /// `now` (`expires_at <= now`); an acquisition stores
    /// [`runtime_lease_expires_at`]`(now, claim.ttl)`. Every successful acquisition must store and
    /// return its [`RuntimeLeaseOwner`]: this lease, the claiming owner, a generation strictly
    /// greater than the previous one for this lease (including when the same owner reacquires),
    /// and that stored expiry. Generations must survive release.
    async fn try_acquire(
        &self,
        claim: RuntimeLeaseClaim<'_>,
    ) -> Result<RuntimeLeaseAcquire, Self::Error>;

    /// Renews an owned lease to expire at [`runtime_lease_expires_at`]`(now, ttl)` for the
    /// store's reading `now`: [`FencedWrite::Applied`] while ownership was still held,
    /// [`FencedWrite::Fenced`] once it is lost.
    ///
    /// Matches lease id, owner id and generation, and never changes the generation.
    async fn renew(
        &self,
        fence: &RuntimeLeaseFence,
        ttl: Duration,
    ) -> Result<FencedWrite, Self::Error>;

    /// Releases an owned lease during cooperative shutdown.
    ///
    /// Matches lease id, owner id and generation and makes the lease
    /// immediately acquirable while keeping its generation, so the next
    /// acquisition still receives a higher generation. Once a release for a
    /// fence has succeeded, every later `renew` with that fence must return
    /// `Ok(FencedWrite::Fenced)`, including a renewal that was sent before the release but
    /// reaches the store after it (dropping a renewal future does not recall
    /// the request). `RuntimeLeaseDbStore` does this with its release marker,
    /// and every double must too.
    async fn release(&self, fence: &RuntimeLeaseFence) -> Result<(), Self::Error>;
}

/// Runs one singleton worker group behind a runtime lease.
///
/// The supervisor stays alive until `shutdown_token` is cancelled. Standby
/// instances retry acquisition periodically. The active owner retries every
/// renewal `Err` until the local deadline, waiting half the renewal interval
/// (capped at one second) after each error. If a renewal succeeds in time the
/// workload keeps running; if the owner reports lost ownership (`Fenced`), or
/// the local deadline passes before a renewal succeeds, the workload is
/// cancelled and stopped before the supervisor returns to standby mode.
/// `start_workload` receives the workload's cancellation token and the
/// [`RuntimeLeaseFence`] of this acquisition.
///
/// The supervisor runs inside a `runtime_lease` span carrying `lease_id` and `owner_id`, and the
/// `generation` of this process's latest acquisition once it has one. Acquisition and renewal
/// failures are edge-triggered: the first of a run is a WARN, repeats are DEBUG, and the first
/// attempt that succeeds again is an INFO.
///
/// A runtime lease protects process-level singleton groups such as schedulers,
/// cleanup loops, outbox dispatchers, and other background producers that must
/// run on only one service instance at a time. It is intentionally separate
/// from task-row processing leases: task leases protect one persisted work item,
/// while runtime leases decide which process is allowed to start a whole worker
/// group.
///
/// The store is the product's `RuntimeLeaseDbStore` (feature `store`), and `health` reports
/// whether it answers ([`RuntimeLeaseHealth`]). A renewal error, including a
/// clock error, neither proves ownership was lost nor extends the deadline.
/// The supervisor does not classify errors by retryability. `Ok(FencedWrite::Fenced)`
/// is a definitive loss of ownership, not an error to retry.
///
/// # Guarantees
///
/// The lease alone is advisory. A leader whose renewal stalls (slow or locked
/// database, process pause, clock skew between hosts) can keep running work
/// after another instance has taken over. Two mechanisms narrow and close
/// that window:
///
/// - **Local deadline.** Every successful acquisition or renewal sets a
///   deadline on the monotonic clock: the instant the request was sent, plus
///   the TTL, minus the safety margin. A failed renewal is retried until that
///   deadline; when the deadline passes before a renewal succeeds, the
///   supervisor cancels the workload token and stops the workload without
///   waiting for the pending renewal call. Cancellation is
///   cooperative: a workload that checks the token before each new unit of
///   work stops starting new work at that point, while one that does not may
///   still start work until `stop_workload` returns, and running work keeps
///   running until the workload's own stop path ends it (for
///   `BackgroundTasks`, abort after its shutdown grace). The deadline narrows the
///   two-leader window but cannot close it for a write that is already in
///   flight.
/// - **Fencing token.** Every acquisition increments the lease generation;
///   renewal never does. The workload receives a [`RuntimeLeaseFence`] for its
///   acquisition. A side-effecting write that checks the fence in the same
///   transaction (see `RuntimeLeaseDbStore::check_fence_in`, feature `store`)
///   is rejected once another acquisition has happened, which closes the
///   window for guarded writes. Unguarded writes have no such protection.
///
/// # Panic isolation
///
/// `start_workload` and `stop_workload` are product closures and run under
/// `catch_unwind`, so a panic does not unwind out of the supervisor. A panic is
/// logged at ERROR with a fixed message and no payload, and is treated as a
/// workload failure: the supervisor does not trust either closure's state after
/// a panic. When `start_workload` panics, there is no returned workload to stop.
/// The supervisor first cancels the token so work already spawned can stop,
/// then releases the just-acquired lease (bounded and best effort, like a
/// late acquisition) so standbys do not wait a full TTL, then waits the standby
/// retry interval before acquiring again, until shutdown. When `stop_workload`
/// panics, the existing release rule still runs: the lease is released after a
/// shutdown or when shutdown was requested, and not after a lost fence or the
/// local deadline.
///
/// # Time
///
/// The supervisor reads no wall clock: its deadlines are monotonic. The store reads the
/// wall-clock time it compares and writes from its own clock when it serves a call
/// (`RuntimeLeaseDbStore`: the clock set on the `ForgeReady` it was connected from), and dates
/// an acquisition or renewal to expire at [`runtime_lease_expires_at`] of that reading. That
/// reading follows the instant the request was sent, so the stored expiry is never earlier than
/// the local deadline assumes.
#[cfg(feature = "store")]
pub async fn run_runtime_lease_supervisor<StartFn, Workload, StopFn, StopFut>(
    store: crate::RuntimeLeaseDbStore,
    config: RuntimeLeaseConfig,
    health: &RuntimeLeaseHealth,
    shutdown_token: CancellationToken,
    start_workload: StartFn,
    stop_workload: StopFn,
) where
    StartFn: FnMut(CancellationToken, RuntimeLeaseFence) -> Workload + Send,
    StopFn: FnMut(Workload) -> StopFut + Send,
    StopFut: Future<Output = ()> + Send,
{
    supervise(
        ObservedStore {
            inner: store,
            health: health.clone(),
        },
        config,
        shutdown_token,
        start_workload,
        stop_workload,
    )
    .await;
}

#[cfg(any(feature = "store", test))]
/// [`run_runtime_lease_supervisor`] over any store: the database store in production, doubles
/// in this crate's tests.
pub(crate) async fn supervise<Store, StartFn, Workload, StopFn, StopFut>(
    store: Store,
    config: RuntimeLeaseConfig,
    shutdown_token: CancellationToken,
    start_workload: StartFn,
    stop_workload: StopFn,
) where
    Store: RuntimeLeaseStore,
    StartFn: FnMut(CancellationToken, RuntimeLeaseFence) -> Workload + Send,
    StopFn: FnMut(Workload) -> StopFut + Send,
    StopFut: Future<Output = ()> + Send,
{
    let span = aster_forge_logging::span!(
        INFO,
        "runtime_lease",
        lease_id = %config.lease_id,
        owner_id = %config.owner_id,
        generation = _
    );
    supervise_runtime_lease(
        store,
        config,
        shutdown_token,
        start_workload,
        stop_workload,
        span.clone(),
    )
    .instrument(span)
    .await;
}

/// Whether a runtime lease's store answers, as its supervisor last saw it: the readiness of a
/// singleton group (#640). The caller makes one (`RuntimeLeaseHealth::default()`), hands it to `run_runtime_lease_supervisor` (feature `store`),
/// and reads it; only the supervisor updates it. Clones share the state.
///
/// [`Self::available`] holds after an acquisition attempt that reached the store (acquired or
/// standing by) and after a renewal that kept the lease. A failed acquisition, a failed or lost
/// renewal, and a renewal abandoned at the lease's local deadline make it unavailable, until the
/// next acquisition or successful renewal reaches the store.
#[derive(Clone, Debug, Default)]
pub struct RuntimeLeaseHealth(std::sync::Arc<LeaseHealthState>);

#[derive(Debug, Default)]
struct LeaseHealthState {
    observed: std::sync::atomic::AtomicBool,
    available: std::sync::atomic::AtomicBool,
}

impl RuntimeLeaseHealth {
    /// Whether the supervisor reached the store at least once (an attempt that failed counts).
    #[must_use]
    pub fn observed(&self) -> bool {
        self.0.observed.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Whether the store answered the supervisor's last acquisition or renewal, and a renewal
    /// kept the lease. See the type's documentation.
    #[must_use]
    pub fn available(&self) -> bool {
        self.0.available.load(std::sync::atomic::Ordering::Acquire)
    }

    #[cfg(any(feature = "store", test))]
    /// Records one outcome. `available` is stored before `observed`: a reader that sees
    /// `observed` also sees this outcome, and `ready` needs both, so no reader takes a stale
    /// `available` for a first observation.
    fn observe(&self, answer: StoreAnswer) {
        self.0.available.store(
            answer == StoreAnswer::Available,
            std::sync::atomic::Ordering::Release,
        );
        self.0
            .observed
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

#[cfg(any(feature = "store", test))]
/// What the store's last answer says about the lease's health: it answered, and a renewal kept
/// the lease, or not.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StoreAnswer {
    Available,
    Unavailable,
}

#[cfg(any(feature = "store", test))]
/// A store that reports each acquisition and renewal outcome to a [`RuntimeLeaseHealth`].
pub(crate) struct ObservedStore<S> {
    pub(crate) inner: S,
    pub(crate) health: RuntimeLeaseHealth,
}

#[cfg(any(feature = "store", test))]
/// Marks the lease unavailable when a renewal future is dropped before it returns (the
/// supervisor abandons a renewal at the lease's local deadline).
struct UnsettledRenewal<'a>(Option<&'a RuntimeLeaseHealth>);

#[cfg(any(feature = "store", test))]
impl Drop for UnsettledRenewal<'_> {
    fn drop(&mut self) {
        if let Some(health) = self.0 {
            health.observe(StoreAnswer::Unavailable);
        }
    }
}

#[cfg(any(feature = "store", test))]
#[async_trait::async_trait]
impl<S: RuntimeLeaseStore> RuntimeLeaseStore for ObservedStore<S> {
    type Error = S::Error;

    async fn try_acquire(
        &self,
        claim: RuntimeLeaseClaim<'_>,
    ) -> Result<RuntimeLeaseAcquire, Self::Error> {
        let result = self.inner.try_acquire(claim).await;
        self.health.observe(if result.is_ok() {
            StoreAnswer::Available
        } else {
            StoreAnswer::Unavailable
        });
        result
    }

    async fn renew(
        &self,
        fence: &RuntimeLeaseFence,
        ttl: Duration,
    ) -> Result<FencedWrite, Self::Error> {
        let mut unsettled = UnsettledRenewal(Some(&self.health));
        let result = self.inner.renew(fence, ttl).await;
        unsettled.0 = None;
        self.health
            .observe(if matches!(result, Ok(FencedWrite::Applied)) {
                StoreAnswer::Available
            } else {
                StoreAnswer::Unavailable
            });
        result
    }

    async fn release(&self, fence: &RuntimeLeaseFence) -> Result<(), Self::Error> {
        self.inner.release(fence).await
    }
}

#[cfg(any(feature = "store", test))]
async fn supervise_runtime_lease<Store, StartFn, Workload, StopFn, StopFut>(
    store: Store,
    config: RuntimeLeaseConfig,
    shutdown_token: CancellationToken,
    mut start_workload: StartFn,
    mut stop_workload: StopFn,
    span: aster_forge_logging::Span,
) where
    Store: RuntimeLeaseStore,
    StartFn: FnMut(CancellationToken, RuntimeLeaseFence) -> Workload + Send,
    StopFn: FnMut(Workload) -> StopFut + Send,
    StopFut: Future<Output = ()> + Send,
{
    let acquire_failures = FailureEdge::new();
    while !shutdown_token.is_cancelled() {
        let sent_at = tokio::time::Instant::now();
        let claim = RuntimeLeaseClaim {
            lease_id: &config.lease_id,
            owner_id: &config.owner_id,
            ttl: config.effective_ttl(),
        };

        let acquire = match store.try_acquire(claim).await {
            Ok(acquire) => {
                if acquire_failures.recovered() == aster_forge_logging::Recovery::RunEnded {
                    aster_forge_logging::info!("runtime lease acquisition recovered");
                }
                acquire
            }
            Err(error) => {
                log_acquire_failure(&acquire_failures, &error);
                sleep_or_shutdown(config.effective_standby_retry_interval(), &shutdown_token).await;
                continue;
            }
        };
        match acquire {
            RuntimeLeaseAcquire::Acquired { owner } => {
                let generation = owner.generation;
                aster_forge_logging::record!(span, generation = generation);
                aster_forge_logging::info!("runtime lease acquired");
                let fence = owner.fence();
                if shutdown_token.is_cancelled() {
                    // Shutdown arrived while the acquisition was in flight.
                    release_on_shutdown(&store, &fence).await;
                    continue;
                }
                if config
                    .local_deadline(sent_at)
                    .is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
                {
                    aster_forge_logging::warn!(
                        "runtime lease acquisition returned after its local deadline; releasing it and backing off"
                    );
                    // Release (bounded, best effort) so a persistently slow
                    // acquirer does not hold the lease against healthy standbys,
                    // then wait like a standby before trying again.
                    release_bounded(&store, &config, &fence, "late_acquisition").await;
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
            RuntimeLeaseAcquire::Standby { owner } => {
                // Every standby interval for the node's whole life: TRACE.
                if let Some(owner) = owner {
                    aster_forge_logging::trace!(
                        active_owner_id = %owner.owner_id,
                        active_generation = owner.generation,
                        active_expires_at = %owner.expires_at,
                        "runtime lease held by another owner"
                    );
                }
                sleep_or_shutdown(config.effective_standby_retry_interval(), &shutdown_token).await;
            }
        }
    }
}

#[cfg(any(feature = "store", test))]
/// Logs one acquisition failure, edge-triggered (#294 P3): the first of a run at WARN, repeats
/// at DEBUG.
fn log_acquire_failure(acquire_failures: &FailureEdge, error: &(dyn std::error::Error + 'static)) {
    if acquire_failures.failed() == aster_forge_logging::FailureRun::Started {
        aster_forge_logging::warn!(
            error,
            "runtime lease acquisition failed; retrying after the standby interval"
        );
    } else {
        aster_forge_logging::debug!(
            error,
            "runtime lease acquisition failed; retrying after the standby interval"
        );
    }
}

#[cfg(any(feature = "store", test))]
/// Why an owned lease stopped.
#[derive(Clone, Copy)]
enum OwnedLeaseExit {
    Shutdown,
    DeadlinePassed,
    Lost,
}

#[cfg(any(feature = "store", test))]
impl OwnedLeaseExit {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Shutdown => "shutdown",
            Self::DeadlinePassed => "deadline_passed",
            Self::Lost => "lost",
        }
    }
}

#[cfg(any(feature = "store", test))]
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
    let workload = std::panic::catch_unwind(AssertUnwindSafe(|| {
        start_workload(workload_token.clone(), fence.clone())
    }));
    let Ok(workload) = workload else {
        aster_forge_logging::error!(
            reason = "start_panicked",
            "runtime lease workload start panicked"
        );
        // The closure may have spawned background work holding clones of the
        // workload token before it panicked: cancel the token so that partial
        // work stops, as the normal path's cancel does. The closure's state is
        // not trusted; give the lease back (bounded, best effort) so standbys
        // do not wait a full TTL, then back off like a standby so a start
        // closure that keeps panicking cannot spin hot.
        workload_token.cancel();
        release_bounded(store, config, &fence, "start_panicked").await;
        sleep_or_shutdown(config.effective_standby_retry_interval(), &shutdown_token).await;
        return;
    };
    let exit = renew_until_exit(store, config, &fence, acquire_sent_at, &shutdown_token).await;

    match exit {
        // Shutdown is the cooperative path; renewal errors were already logged.
        OwnedLeaseExit::Shutdown => {}
        OwnedLeaseExit::DeadlinePassed => aster_forge_logging::warn!(
            "runtime lease local deadline passed before renewal succeeded; stopping workload"
        ),
        OwnedLeaseExit::Lost => aster_forge_logging::warn!("runtime lease ownership lost"),
    }
    workload_token.cancel();
    // The owning async block runs the product closure and drops its future inside
    // the unwind boundary, so neither construction nor polling can skip the release
    // rule below.
    let stopped = AssertUnwindSafe(async { stop_workload(workload).await })
        .catch_unwind()
        .await;
    if stopped.is_err() {
        aster_forge_logging::error!(
            exit = exit.as_str(),
            reason = "stop_panicked",
            "runtime lease workload stop panicked"
        );
    }
    aster_forge_logging::debug!(exit = exit.as_str(), "runtime lease workload stopped");

    // Shutdown may also arrive while the workload is stopping after a lost
    // deadline or renewal; release then too, so a renewal that succeeded
    // in the store does not hold the lease until it expires. A stale fence
    // cannot touch a lease another instance has taken over.
    if matches!(exit, OwnedLeaseExit::Shutdown) || shutdown_token.is_cancelled() {
        release_on_shutdown(store, &fence).await;
    }
}

#[cfg(any(feature = "store", test))]
/// Releases `fence` with the renewal interval as its bound, so a stalled store cannot keep the
/// lease held against standbys. Best effort: failures are logged at WARN. `reason` records why
/// the lease is being given back (`late_acquisition` or `start_panicked`); callers back off
/// afterwards.
async fn release_bounded<Store: RuntimeLeaseStore>(
    store: &Store,
    config: &RuntimeLeaseConfig,
    fence: &RuntimeLeaseFence,
    reason: &'static str,
) {
    match tokio::time::timeout(config.effective_renew_interval(), store.release(fence)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => aster_forge_logging::warn!(
            reason,
            error = &error as &dyn std::error::Error,
            "failed to release runtime lease"
        ),
        Err(_) => aster_forge_logging::warn!(reason, "releasing runtime lease timed out"),
    }
}

#[cfg(any(feature = "store", test))]
async fn release_on_shutdown<Store: RuntimeLeaseStore>(store: &Store, fence: &RuntimeLeaseFence) {
    if let Err(error) = store.release(fence).await {
        aster_forge_logging::warn!(
            error = &error as &dyn std::error::Error,
            "failed to release runtime lease during shutdown"
        );
    }
}

#[cfg(any(feature = "store", test))]
/// Renews the lease until shutdown, loss, or the local deadline.
///
/// The deadline races both the idle wait and the renewal call itself, so a
/// stalled store cannot keep the workload running past it. Renewals are sent
/// every renew interval measured from the previous send, so a slow but
/// successful renewal does not push the next one toward the deadline. Every
/// renewal `Err` is retried at the shorter interval until the deadline;
/// a `Fenced` answer stops the workload immediately.
async fn renew_until_exit<Store: RuntimeLeaseStore>(
    store: &Store,
    config: &RuntimeLeaseConfig,
    fence: &RuntimeLeaseFence,
    acquire_sent_at: tokio::time::Instant,
    shutdown_token: &CancellationToken,
) -> OwnedLeaseExit {
    let renew_interval = config.effective_renew_interval();
    let retry_interval = config.effective_renew_retry_interval();
    let renew_failures = FailureEdge::new();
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
            Ok(FencedWrite::Applied) => {
                // The renewal may resolve in the same poll in which the old
                // deadline elapsed, before its timer fired: a renewal that
                // lands after the deadline must not extend it.
                if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                    return OwnedLeaseExit::DeadlinePassed;
                }
                if renew_failures.recovered() == aster_forge_logging::Recovery::RunEnded {
                    aster_forge_logging::info!("runtime lease renewal recovered");
                }
                deadline = config.local_deadline(sent_at);
                next_send = sent_at.checked_add(renew_interval);
                aster_forge_logging::trace!("runtime lease renewed");
            }
            Ok(FencedWrite::Fenced) => return OwnedLeaseExit::Lost,
            Err(error) => {
                let error = &error as &dyn std::error::Error;
                if renew_failures.failed() == aster_forge_logging::FailureRun::Started {
                    aster_forge_logging::warn!(
                        error,
                        "runtime lease renewal failed; retrying until the local deadline"
                    );
                } else {
                    aster_forge_logging::debug!(
                        error,
                        "runtime lease renewal failed; retrying until the local deadline"
                    );
                }
                next_send = tokio::time::Instant::now().checked_add(retry_interval);
            }
        }
    }
}

#[cfg(any(feature = "store", test))]
async fn sleep_until_or_forever(instant: Option<tokio::time::Instant>) {
    match instant {
        Some(instant) => tokio::time::sleep_until(instant).await,
        None => std::future::pending().await,
    }
}

#[cfg(any(feature = "store", test))]
async fn sleep_or_shutdown(duration: Duration, shutdown_token: &CancellationToken) {
    tokio::select! {
        biased;
        () = shutdown_token.cancelled() => {}
        () = tokio::time::sleep(duration) => {}
    }
}

#[cfg(any(feature = "store", test))]
fn duration_half(duration: Duration) -> Duration {
    Duration::from_secs_f64(duration.as_secs_f64() / 2.0)
}

#[cfg(any(feature = "store", test))]
fn duration_third(duration: Duration) -> Duration {
    Duration::from_secs_f64(duration.as_secs_f64() / 3.0)
}

#[cfg(test)]
mod tests;
