//! Scheduled runtime task catalog and runner primitives.
//!
//! A scheduled task is a product-owned runtime job with a stable name and interval. Forge keeps
//! the reusable coordination contract here: products register catalog entries, a store atomically
//! claims due firings, and the runner records one panic-protected execution before advancing the
//! next due timestamp. The database implementation is `ScheduledTaskDbStore` (feature `store`).
//!
//! # Time
//!
//! The store dates catalog rows, claims and completions from its own clock
//! (`ScheduledTaskDbStore`: the clock set on its `ForgeReady`), and computes a completed task's
//! next due time from its reading plus the task's interval. The runner reads that same clock,
//! through [`ScheduledTaskStore::clock`], only for what it measures itself: when a body started
//! and finished, which the outcome hook records and the completion stores as the last finish.
//! One handle serves both by construction (#404).

mod observed_lease_store;

use std::future::Future;
use std::marker::PhantomData;
use std::time::Duration;

use aster_forge_db::clock::Clock;
use aster_forge_logging::{FailureEdge, Instrument};
use aster_forge_utils::numbers::duration_to_u64_millis_saturating;
use chrono::{DateTime, Utc};
use futures::FutureExt;
use tokio_util::sync::CancellationToken;

use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::reverse_dns::ReverseDns;

use crate::runtime::panic_payload_message;
use crate::{
    BackgroundTasks, RecordedTaskHooks, RegisteredRuntimeTaskKind, ScheduledTaskKey,
    periodic_sleep_duration,
};
use observed_lease_store::ObservedLeaseStore;

/// One scheduled runtime task entry registered by a product runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduledTaskCatalogEntry<'a> {
    /// The task's namespace and name.
    pub key: &'a ScheduledTaskKey,
    /// Operator-facing display name.
    pub display_name: &'a str,
}

/// Request to atomically claim one due scheduled task firing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduledTaskClaimRequest<'a> {
    /// The task to claim.
    pub key: &'a ScheduledTaskKey,
    /// The claiming process's runtime id.
    pub owner_id: &'a RuntimeId,
    /// Claim TTL, from the store's reading when it claims. Another runtime may reclaim after
    /// this duration.
    pub claim_ttl: Duration,
}

/// Claimed scheduled task firing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledTaskClaim {
    /// The claimed task.
    pub key: ScheduledTaskKey,
    /// The runtime id of the process that owns this claim.
    pub owner_id: RuntimeId,
    /// Due timestamp that was claimed.
    pub scheduled_at: DateTime<Utc>,
    /// Claim acquisition timestamp.
    pub claimed_at: DateTime<Utc>,
    /// Claim expiry timestamp.
    pub claim_expires_at: DateTime<Utc>,
}

/// Completion update for a claimed scheduled task.
///
/// The store dates the completion with its own reading and sets the next due time to that
/// reading plus [`Self::interval`], so time spent after the body (the outcome hook, the store
/// call) never makes the row's times stale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledTaskCompletion {
    /// Claimed firing to complete.
    pub claim: ScheduledTaskClaim,
    /// When the task body finished, by the runner's clock: a measurement, like the
    /// `finished_at` the outcome hook gets. The store keeps it as the task's last finish.
    pub finished_at: DateTime<Utc>,
    /// The task's interval: the next firing is due this long after the store's reading when it
    /// completes this one.
    pub interval: Duration,
}

/// Renewal update for a claim whose task body is still running.
///
/// The store must apply the same ownership predicate as completion (task key,
/// owner id, and claim acquisition timestamp), so a renewal can never revive a
/// claim another runtime has already reclaimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduledTaskClaimRenewal<'a> {
    /// Owned claim to renew.
    pub claim: &'a ScheduledTaskClaim,
    /// Fresh claim TTL, applied from the store's reading when it renews.
    pub claim_ttl: Duration,
}

/// Persistence contract used by scheduled task runners.
///
/// The store reads the current time from its own clock when it serves a call, and derives every
/// time it writes from that reading; only a completion carries a time, the runner's measured
/// [`ScheduledTaskCompletion::finished_at`].
#[async_trait::async_trait]
pub trait ScheduledTaskStore: Clone + Send + Sync + 'static {
    /// Store error type.
    type Error: std::error::Error + Send + Sync + 'static;

    /// The clock the store dates its rows with (for `ScheduledTaskDbStore`, the one set on its
    /// `ForgeReady`). The runner reads it for a body's start and finish, so the runner's times
    /// and the store's come from one source.
    fn clock(&self) -> &Clock;

    /// Ensures one scheduled task is present in the catalog. A task the catalog does not hold
    /// yet is due at once: its first due time is the store's reading.
    async fn ensure_scheduled_task(
        &self,
        entry: ScheduledTaskCatalogEntry<'_>,
    ) -> std::result::Result<(), Self::Error>;

    /// Attempts to claim one due scheduled task firing.
    async fn claim_scheduled_task(
        &self,
        request: ScheduledTaskClaimRequest<'_>,
    ) -> std::result::Result<Option<ScheduledTaskClaim>, Self::Error>;

    /// Renews an owned claim while the task body is still running.
    ///
    /// Returning `Ok(false)` means the ownership predicate did not match, so
    /// the worker must treat the claim as lost and stop renewing. Returning
    /// `Err(_)` is treated as transient and retried on the next renewal tick.
    async fn renew_scheduled_task_claim(
        &self,
        renewal: ScheduledTaskClaimRenewal<'_>,
    ) -> std::result::Result<bool, Self::Error>;

    /// Releases an owned claim whose task body never started, keeping the
    /// due timestamp so another runtime can claim the same firing at once.
    ///
    /// The store must apply the completion ownership predicate (task key,
    /// owner id and claim acquisition timestamp) so a claim another runtime
    /// has taken over is never cleared. Returns whether the claim was released.
    async fn release_scheduled_task_claim(
        &self,
        claim: &ScheduledTaskClaim,
    ) -> std::result::Result<bool, Self::Error>;

    /// Completes a claimed firing and advances the next due timestamp to the store's reading
    /// plus the completion's interval.
    async fn complete_scheduled_task(
        &self,
        completion: ScheduledTaskCompletion,
    ) -> std::result::Result<bool, Self::Error>;
}

/// Configuration for one scheduled periodic runtime task worker.
pub struct ScheduledPeriodicTask<Name, State, Store, IntervalFn, TaskFn, PanicFn, RecordFn> {
    /// Product task identifier.
    pub name: Name,
    /// The task's namespace and name in the scheduled task catalog.
    pub key: ScheduledTaskKey,
    /// Operator-facing display name.
    pub display_name: &'static str,
    /// This process's runtime id.
    pub owner_id: RuntimeId,
    /// Claim TTL used to recover from crashed workers.
    pub claim_ttl: Duration,
    /// Reads the latest product-configured interval.
    pub interval_fn: IntervalFn,
    /// Optional upper bound for positive jitter.
    pub jitter_cap: Option<Duration>,
    /// Shared shutdown token.
    pub shutdown_token: CancellationToken,
    /// Product runtime state passed to callbacks.
    pub state: State,
    /// Scheduled task store; its [`ScheduledTaskStore::clock`] dates the body's start and finish.
    pub store: Store,
    /// Product callbacks for execution, panic conversion, and recording.
    pub hooks: RecordedTaskHooks<TaskFn, PanicFn, RecordFn>,
}

/// Configuration for a leased group of scheduled runtime tasks.
///
/// This is the high-level entrypoint for multi-instance Aster services. Forge
/// supervises the runtime lease under the process's runtime id, creates the
/// lease-scoped [`BackgroundTasks`] group, and wires every declared scheduled
/// task into the shared catalog store. Product code only declares singleton
/// workers and scheduled task bodies through [`ScheduledRuntimeTaskGroup`].
#[derive(Clone)]
pub struct LeasedScheduledRuntimeConfig<
    Name,
    Outcome,
    State,
    LeaseStore,
    ScheduleStore,
    PanicFn,
    RecordFn,
> {
    status: Option<crate::TaskRuntimeStatus>,
    namespace: ReverseDns,
    lease_id: ReverseDns,
    owner_id: RuntimeId,
    lease_store: LeaseStore,
    schedule_store: ScheduleStore,
    claim_ttl: Duration,
    lease_ttl: Duration,
    lease_renew_interval: Duration,
    lease_standby_retry_interval: Duration,
    lease_safety_margin: Duration,
    state: State,
    panic_outcome: PanicFn,
    record_outcome: RecordFn,
    _name: PhantomData<fn() -> Name>,
    _outcome: PhantomData<fn() -> Outcome>,
}

impl<Name, Outcome, State, LeaseStore, ScheduleStore, PanicFn, RecordFn>
    LeasedScheduledRuntimeConfig<Name, Outcome, State, LeaseStore, ScheduleStore, PanicFn, RecordFn>
{
    /// Creates configuration for one leased scheduled runtime task group.
    ///
    /// `namespace` is the product's namespace in the scheduled task catalog (the namespace of
    /// every [`ScheduledTaskKey`] the group registers), and `lease_id` names the runtime lease
    /// that elects the group's leader. Both are reverse-DNS constants, for example
    /// `com.astercosm.drive` and `com.astercosm.drive.background-tasks`, so a malformed value
    /// fails to compile. `owner_id` is the process's runtime id, generated once at startup
    /// ([`RuntimeId::generate`]) and shared with every store that records the instance (the mail
    /// outbox's `claimed_by`): it owns the lease and every scheduled task claim. The runner dates
    /// each body's start and finish with the schedule store's own clock
    /// ([`ScheduledTaskStore::clock`]).
    #[expect(
        clippy::too_many_arguments,
        reason = "every argument is required: the group's identity, its stores and its product callbacks"
    )]
    pub fn new<RecordFut>(
        namespace: ReverseDns,
        lease_id: ReverseDns,
        owner_id: RuntimeId,
        lease_store: LeaseStore,
        schedule_store: ScheduleStore,
        state: State,
        panic_outcome: PanicFn,
        record_outcome: RecordFn,
    ) -> Self
    where
        PanicFn: Fn(String) -> Outcome,
        RecordFn:
            Fn(State, Name, ScheduledTaskClaim, DateTime<Utc>, DateTime<Utc>, Outcome) -> RecordFut,
        RecordFut: Future<Output = ()> + Send + 'static,
    {
        Self {
            status: None,
            namespace,
            lease_id,
            owner_id,
            lease_store,
            schedule_store,
            claim_ttl: Duration::from_mins(2),
            lease_ttl: aster_forge_runtime::DEFAULT_RUNTIME_LEASE_TTL,
            lease_renew_interval: Duration::from_secs(10),
            lease_standby_retry_interval: aster_forge_runtime::DEFAULT_RUNTIME_LEASE_RETRY_INTERVAL,
            lease_safety_margin: Duration::ZERO,
            state,
            panic_outcome,
            record_outcome,
            _name: PhantomData,
            _outcome: PhantomData,
        }
    }

    /// Observes scheduler availability. A healthy standby is ready without owning the lease.
    #[must_use]
    pub fn status(mut self, status: crate::TaskRuntimeStatus) -> Self {
        self.status = Some(status);
        self
    }

    /// Sets the scheduled task claim TTL.
    #[must_use]
    pub const fn claim_ttl(mut self, claim_ttl: Duration) -> Self {
        self.claim_ttl = claim_ttl;
        self
    }

    /// Sets the runtime lease TTL.
    #[must_use]
    pub const fn lease_ttl(mut self, lease_ttl: Duration) -> Self {
        self.lease_ttl = lease_ttl;
        self
    }

    /// Sets the runtime lease renewal interval for the active owner.
    #[must_use]
    pub const fn lease_renew_interval(mut self, lease_renew_interval: Duration) -> Self {
        self.lease_renew_interval = lease_renew_interval;
        self
    }

    /// Sets the standby retry interval while another process owns the lease.
    #[must_use]
    pub const fn lease_standby_retry_interval(
        mut self,
        lease_standby_retry_interval: Duration,
    ) -> Self {
        self.lease_standby_retry_interval = lease_standby_retry_interval;
        self
    }

    /// Sets the margin subtracted from the lease TTL for the leader's local
    /// deadline; zero (the default) selects one fifth of the TTL. See
    /// [`aster_forge_runtime::RuntimeLeaseConfig::safety_margin`].
    #[must_use]
    pub const fn lease_safety_margin(mut self, lease_safety_margin: Duration) -> Self {
        self.lease_safety_margin = lease_safety_margin;
        self
    }

    /// Runs this configured leased scheduled runtime group until shutdown.
    ///
    /// Prefer this method at product entrypoints because it keeps the call
    /// shaped like a component declaration: configure shared resources once,
    /// then declare workers and scheduled tasks in the closure.
    pub async fn run<ConfigureFn>(self, shutdown_token: CancellationToken, configure: ConfigureFn)
    where
        Name: RegisteredRuntimeTaskKind + Send + Sync + 'static,
        State: Clone + Send + Sync + 'static,
        LeaseStore: aster_forge_runtime::RuntimeLeaseStore,
        ScheduleStore: ScheduledTaskStore,
        ConfigureFn: for<'a> FnMut(
                &mut ScheduledRuntimeTaskGroup<
                    'a,
                    Name,
                    State,
                    ScheduleStore,
                    PanicFn,
                    RecordFn,
                    Outcome,
                >,
            ) + Send
            + 'static,
        PanicFn: Clone + Fn(String) -> Outcome + Send + Sync + 'static,
        RecordFn: Clone + Send + Sync + 'static,
        Outcome: Send + 'static,
    {
        run_leased_scheduled_runtime_tasks(self, shutdown_token, configure).await;
    }

    fn into_parts(
        self,
    ) -> LeasedScheduledRuntimeParts<State, LeaseStore, ScheduleStore, PanicFn, RecordFn> {
        let owner_id = self.owner_id;
        let lease_config =
            aster_forge_runtime::RuntimeLeaseConfig::new(self.lease_id.clone(), owner_id.clone())
                .ttl(self.lease_ttl)
                .renew_interval(self.lease_renew_interval)
                .standby_retry_interval(self.lease_standby_retry_interval)
                .safety_margin(self.lease_safety_margin);
        LeasedScheduledRuntimeParts {
            namespace: self.namespace,
            owner_id,
            lease_store: self.lease_store,
            schedule_store: self.schedule_store,
            claim_ttl: self.claim_ttl,
            state: self.state,
            panic_outcome: self.panic_outcome,
            record_outcome: self.record_outcome,
            lease_config,
        }
    }
}

struct LeasedScheduledRuntimeParts<State, LeaseStore, ScheduleStore, PanicFn, RecordFn> {
    namespace: ReverseDns,
    owner_id: RuntimeId,
    lease_store: LeaseStore,
    schedule_store: ScheduleStore,
    claim_ttl: Duration,
    state: State,
    panic_outcome: PanicFn,
    record_outcome: RecordFn,
    lease_config: aster_forge_runtime::RuntimeLeaseConfig,
}

/// Lease-scoped task group used by product registration closures.
///
/// A value of this type exists only while Forge is building the worker group
/// for one lease acquisition. Use [`Self::singleton_worker`] for singleton workers that
/// should run only on the active owner, and [`Self::scheduled`] for tasks that
/// should additionally coordinate each firing through the scheduled task
/// catalog.
pub struct ScheduledRuntimeTaskGroup<'a, Name, State, Store, PanicFn, RecordFn, Outcome> {
    tasks: &'a mut BackgroundTasks,
    namespace: ReverseDns,
    owner_id: RuntimeId,
    lease_fence: aster_forge_runtime::RuntimeLeaseFence,
    claim_ttl: Duration,
    shutdown_token: CancellationToken,
    state: State,
    store: Store,
    panic_outcome: PanicFn,
    record_outcome: RecordFn,
    _name: std::marker::PhantomData<Name>,
    _outcome: std::marker::PhantomData<Outcome>,
}

impl<Name, State, Store, PanicFn, RecordFn, Outcome>
    ScheduledRuntimeTaskGroup<'_, Name, State, Store, PanicFn, RecordFn, Outcome>
where
    State: Clone + Send + Sync + 'static,
{
    /// Spawns one lease-scoped singleton worker into this group.
    pub fn singleton_worker<WorkerFn, WorkerFut>(&mut self, worker: WorkerFn)
    where
        WorkerFn: FnOnce(CancellationToken, State) -> WorkerFut,
        WorkerFut: Future<Output = ()> + Send + 'static,
    {
        self.tasks
            .push(worker(self.shutdown_token.clone(), self.state.clone()));
    }

    /// Returns a clone of the lease-scoped shutdown token.
    ///
    /// It is cancelled when the lease is lost, its local deadline passes, or the
    /// process shuts down. Long task bodies can capture it to stop early.
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown_token.clone()
    }

    /// Returns the fence of the lease acquisition this group runs under.
    ///
    /// Capture it in task closures with destructive side effects and pass it
    /// to `aster_forge_runtime::RuntimeLeaseDbStore::check_fence_in` inside the
    /// transaction that commits them; a stale former leader's transaction is
    /// then rejected, and the returned witness dates the writes
    /// (`clock.now(&fenced)`). The group is rebuilt on every acquisition, so the fence
    /// captured here always belongs to the workers it is handed to.
    pub fn lease_fence(&self) -> aster_forge_runtime::RuntimeLeaseFence {
        self.lease_fence.clone()
    }

    /// Returns a clone of the product runtime state.
    pub fn state(&self) -> State {
        self.state.clone()
    }
}

impl<Name, State, Store, PanicFn, RecordFn, Outcome>
    ScheduledRuntimeTaskGroup<'_, Name, State, Store, PanicFn, RecordFn, Outcome>
where
    Name: RegisteredRuntimeTaskKind + Send + Sync + 'static,
    State: Clone + Send + Sync + 'static,
    Store: ScheduledTaskStore,
    PanicFn: Clone + Fn(String) -> Outcome + Send + Sync + 'static,
    RecordFn: Clone + Send + Sync + 'static,
    Outcome: Send + 'static,
{
    /// Registers one scheduled runtime task in the lease-scoped worker group.
    ///
    /// The task's catalog key is the group's namespace and `name`'s wire value
    /// ([`RegisteredRuntimeTaskKind::wire_value`]). The wire value is already a validated
    /// [`ScheduledTaskName`](crate::ScheduledTaskName), checked at compile time by
    /// [`crate::runtime_task_registry!`], so registration cannot fail and the group never starts
    /// without one of its scheduled tasks.
    pub fn scheduled<IntervalFn, TaskFn, TaskFut, RecordFut>(
        &mut self,
        name: Name,
        interval_fn: IntervalFn,
        jitter_cap: Option<Duration>,
        task_fn: TaskFn,
    ) where
        IntervalFn: Fn(&State) -> Duration + Send + Sync + 'static,
        TaskFn: Fn(State) -> TaskFut + Send + Sync + 'static,
        TaskFut: Future<Output = Outcome> + Send + 'static,
        RecordFn:
            Fn(State, Name, ScheduledTaskClaim, DateTime<Utc>, DateTime<Utc>, Outcome) -> RecordFut,
        RecordFut: Future<Output = ()> + Send + 'static,
    {
        let key = ScheduledTaskKey::new(self.namespace.clone(), name.wire_value().clone());
        self.tasks
            .push(run_scheduled_periodic_task(ScheduledPeriodicTask {
                name,
                key,
                display_name: name.display_name(),
                owner_id: self.owner_id.clone(),
                claim_ttl: self.claim_ttl,
                interval_fn,
                jitter_cap,
                shutdown_token: self.shutdown_token.clone(),
                state: self.state.clone(),
                store: self.store.clone(),
                hooks: RecordedTaskHooks::new(
                    task_fn,
                    self.panic_outcome.clone(),
                    self.record_outcome.clone(),
                ),
            }));
    }
}

/// Runs a lease-supervised scheduled runtime task group until shutdown.
///
/// Forge owns the lifecycle glue: owner id generation, runtime lease
/// supervision, lease-scoped shutdown token creation, scheduled task catalog
/// registration, and graceful worker shutdown. Product code supplies the
/// runtime config and a closure that declares workers and scheduled tasks.
async fn run_leased_scheduled_runtime_tasks<
    Name,
    Outcome,
    State,
    LeaseStore,
    ScheduleStore,
    ConfigureFn,
    PanicFn,
    RecordFn,
>(
    config: LeasedScheduledRuntimeConfig<
        Name,
        Outcome,
        State,
        LeaseStore,
        ScheduleStore,
        PanicFn,
        RecordFn,
    >,
    shutdown_token: CancellationToken,
    mut configure: ConfigureFn,
) where
    Name: RegisteredRuntimeTaskKind + Send + Sync + 'static,
    State: Clone + Send + Sync + 'static,
    LeaseStore: aster_forge_runtime::RuntimeLeaseStore,
    ScheduleStore: ScheduledTaskStore,
    ConfigureFn: for<'a> FnMut(
            &mut ScheduledRuntimeTaskGroup<
                'a,
                Name,
                State,
                ScheduleStore,
                PanicFn,
                RecordFn,
                Outcome,
            >,
        ) + Send
        + 'static,
    PanicFn: Clone + Fn(String) -> Outcome + Send + Sync + 'static,
    RecordFn: Clone + Send + Sync + 'static,
    Outcome: Send + 'static,
{
    let status = config.status.clone();
    let _running = status.as_ref().map(crate::TaskRuntimeStatus::start);
    let parts = config.into_parts();
    let LeasedScheduledRuntimeParts {
        namespace,
        owner_id,
        lease_store,
        schedule_store,
        claim_ttl,
        state,
        panic_outcome,
        record_outcome,
        lease_config,
    } = parts;

    aster_forge_runtime::run_runtime_lease_supervisor(
        ObservedLeaseStore {
            inner: lease_store,
            status,
        },
        lease_config,
        shutdown_token,
        move |leased_shutdown_token, lease_fence| {
            let mut tasks = BackgroundTasks::with_shutdown_token(leased_shutdown_token);
            let group_shutdown_token = tasks.shutdown_token();
            let mut group = ScheduledRuntimeTaskGroup {
                tasks: &mut tasks,
                namespace: namespace.clone(),
                owner_id: owner_id.clone(),
                lease_fence,
                claim_ttl,
                shutdown_token: group_shutdown_token,
                state: state.clone(),
                store: schedule_store.clone(),
                panic_outcome: panic_outcome.clone(),
                record_outcome: record_outcome.clone(),
                _name: std::marker::PhantomData,
                _outcome: std::marker::PhantomData,
            };
            configure(&mut group);
            tasks
        },
        |background_tasks| async move {
            background_tasks.shutdown().await;
        },
    )
    .await;
}

/// Runs a scheduled periodic task until shutdown.
///
/// Unlike [`crate::run_periodic_task`], this runner first claims a due catalog row. If the row is
/// not due, or another process owns a fresh claim, the worker skips that iteration. Successful and
/// failed task outcomes both complete the claim and advance `next_run_at`; crashes and process
/// exits before completion are recovered by claim expiry.
///
/// While the task body runs, a renewal loop extends the claim at
/// [`scheduled_claim_renew_interval`] ticks, so a task that outlives `claim_ttl` is not reclaimed
/// and executed twice by another runtime. Renewal failures never abort the task body: a lost
/// claim only stops the renewal loop, and completion still guards on ownership.
pub async fn run_scheduled_periodic_task<
    Name,
    State,
    Store,
    IntervalFn,
    TaskFn,
    TaskFut,
    PanicFn,
    RecordFn,
    RecordFut,
    Outcome,
>(
    task: ScheduledPeriodicTask<Name, State, Store, IntervalFn, TaskFn, PanicFn, RecordFn>,
) where
    Name: Copy + Send + 'static,
    State: Clone + Send + Sync + 'static,
    Store: ScheduledTaskStore,
    IntervalFn: Fn(&State) -> Duration + Send + Sync + 'static,
    TaskFn: Fn(State) -> TaskFut + Send + Sync + 'static,
    TaskFut: Future<Output = Outcome> + Send + 'static,
    PanicFn: Fn(String) -> Outcome + Send + Sync + 'static,
    RecordFn: Fn(State, Name, ScheduledTaskClaim, DateTime<Utc>, DateTime<Utc>, Outcome) -> RecordFut
        + Send
        + Sync
        + 'static,
    RecordFut: Future<Output = ()> + Send + 'static,
    Outcome: Send + 'static,
{
    if task.shutdown_token.is_cancelled() {
        return;
    }

    // One failure run per task: a store outage fails every tick until it ends (#294 P3).
    let tick_failures = FailureEdge::new();
    let clock_failures = FailureEdge::new();
    run_scheduled_periodic_iteration(&task, &tick_failures, &clock_failures)
        .instrument(aster_forge_logging::span!(
            INFO,
            "scheduled_task",
            task = task.key.name().as_str()
        ))
        .await;

    loop {
        let sleep_duration =
            periodic_sleep_duration((task.interval_fn)(&task.state), task.jitter_cap);
        tokio::select! {
            biased;
            () = task.shutdown_token.cancelled() => break,
            () = tokio::time::sleep(sleep_duration) => {}
        }

        if task.shutdown_token.is_cancelled() {
            break;
        }

        run_scheduled_periodic_iteration(&task, &tick_failures, &clock_failures)
            .instrument(aster_forge_logging::span!(
                INFO,
                "scheduled_task",
                task = task.key.name().as_str()
            ))
            .await;
    }
}

/// Derives the claim renewal tick from the claim TTL.
///
/// Renewing three times per TTL window means two consecutive missed ticks still
/// leave one renewal before expiry. The floor keeps `tokio::time::interval`
/// away from a zero period for pathological TTLs.
#[must_use]
pub fn scheduled_claim_renew_interval(claim_ttl: Duration) -> Duration {
    (claim_ttl / 3).max(Duration::from_millis(10))
}

/// Renews one owned scheduled task claim until stopped or the claim is lost.
///
/// Mirrors the background task heartbeat loop: `Ok(false)` means the ownership
/// predicate no longer matches (another runtime reclaimed the firing), so the
/// loop stops; `Err(_)` is logged and retried on the next tick. The loop never
/// aborts the running task body — completion still guards on ownership.
pub async fn run_scheduled_claim_renewal_loop<Store>(
    store: Store,
    claim: ScheduledTaskClaim,
    claim_ttl: Duration,
    interval: Duration,
    stop_token: CancellationToken,
) where
    Store: ScheduledTaskStore,
{
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;

    loop {
        tokio::select! {
            () = stop_token.cancelled() => return,
            _ = ticker.tick() => {
                let renewal = ScheduledTaskClaimRenewal {
                    claim: &claim,
                    claim_ttl,
                };
                let result = tokio::select! {
                    () = stop_token.cancelled() => return,
                    result = store.renew_scheduled_task_claim(renewal) => result,
                };

                match result {
                    Ok(true) => {}
                    Ok(false) => {
                        aster_forge_logging::warn!(
                            task = claim.key.name().as_str(),
                            "scheduled task claim lost; stopping claim renewal"
                        );
                        return;
                    }
                    Err(error) => {
                        aster_forge_logging::warn!(
                            task = claim.key.name().as_str(),
                            error = &error as &dyn std::error::Error,
                            "scheduled task claim renewal failed; retrying next tick"
                        );
                    }
                }
            }
        }
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "Catalog ensure, fenced claim, renewal, panic capture, recording, and completion form one scheduled iteration."
)]
async fn run_scheduled_periodic_iteration<
    Name,
    State,
    Store,
    IntervalFn,
    TaskFn,
    TaskFut,
    PanicFn,
    RecordFn,
    RecordFut,
    Outcome,
>(
    task: &ScheduledPeriodicTask<Name, State, Store, IntervalFn, TaskFn, PanicFn, RecordFn>,
    tick_failures: &FailureEdge,
    clock_failures: &FailureEdge,
) where
    Name: Copy + Send + 'static,
    State: Clone + Send + Sync + 'static,
    Store: ScheduledTaskStore,
    IntervalFn: Fn(&State) -> Duration + Send + Sync + 'static,
    TaskFn: Fn(State) -> TaskFut + Send + Sync + 'static,
    TaskFut: Future<Output = Outcome> + Send + 'static,
    PanicFn: Fn(String) -> Outcome + Send + Sync + 'static,
    RecordFn: Fn(State, Name, ScheduledTaskClaim, DateTime<Utc>, DateTime<Utc>, Outcome) -> RecordFut
        + Send
        + Sync
        + 'static,
    RecordFut: Future<Output = ()> + Send + 'static,
    Outcome: Send + 'static,
{
    if let Err(error) = task
        .store
        .ensure_scheduled_task(ScheduledTaskCatalogEntry {
            key: &task.key,
            display_name: task.display_name,
        })
        .await
    {
        log_tick_failure(tick_failures, "ensure_catalog", &error);
        return;
    }

    // The runtime may have been cancelled (lease deadline or shutdown) while
    // the catalog row was being ensured; do not take a claim it cannot run.
    if task.shutdown_token.is_cancelled() {
        return;
    }

    let claim = match task
        .store
        .claim_scheduled_task(ScheduledTaskClaimRequest {
            key: &task.key,
            owner_id: &task.owner_id,
            claim_ttl: task.claim_ttl,
        })
        .await
    {
        Ok(Some(claim)) => {
            log_tick_recovery(tick_failures);
            aster_forge_logging::debug!(
                decision = "acquired",
                claim_ttl_ms = duration_to_u64_millis_saturating(task.claim_ttl),
                "scheduled task claimed"
            );
            claim
        }
        Ok(None) => {
            log_tick_recovery(tick_failures);
            aster_forge_logging::debug!(
                decision = "declined",
                "scheduled task not claimed: not due, or another runtime holds a fresh claim"
            );
            return;
        }
        Err(error) => {
            log_tick_failure(tick_failures, "claim", &error);
            return;
        }
    };

    // The claim call may have outlived the lease's local deadline (or the
    // process began shutting down). Do not start the body then; give the
    // firing back so the next leader can claim it without waiting for the
    // claim to expire.
    if task.shutdown_token.is_cancelled() {
        match task.store.release_scheduled_task_claim(&claim).await {
            Ok(true) => aster_forge_logging::debug!(
                "scheduled task claimed after its runtime was cancelled; claim released"
            ),
            Ok(false) => aster_forge_logging::warn!(
                "scheduled task claim was not released because ownership changed"
            ),
            Err(error) => aster_forge_logging::warn!(
                error = &error as &dyn std::error::Error,
                "failed to release a scheduled task claim; it expires after its TTL"
            ),
        }
        return;
    }

    let renewal_stop = task.shutdown_token.child_token();
    let renewal_handle = tokio::spawn(run_scheduled_claim_renewal_loop(
        task.store.clone(),
        claim.clone(),
        task.claim_ttl,
        scheduled_claim_renew_interval(task.claim_ttl),
        renewal_stop.clone(),
    ));

    let started_at = crate::runtime::measured(task.store.clock(), clock_failures, "start");
    let started = std::time::Instant::now();
    let outcome = match std::panic::AssertUnwindSafe((task.hooks.task_fn)(task.state.clone()))
        .catch_unwind()
        .await
    {
        Ok(outcome) => outcome,
        Err(panic) => {
            let panic_message = panic_payload_message(&panic);
            aster_forge_logging::error!("scheduled task panicked");
            (task.hooks.panic_outcome)(panic_message)
        }
    };
    let finished_at = crate::runtime::measured(task.store.clock(), clock_failures, "finish");

    renewal_stop.cancel();
    if let Err(error) = renewal_handle.await {
        aster_forge_logging::warn!(
            error = &error as &dyn std::error::Error,
            "scheduled task claim renewal worker stopped unexpectedly"
        );
    }
    // An unreadable clock is logged by `measured`. Without a finish there is no time to complete
    // the firing with, so its claim expires after its TTL; without a start only the outcome goes
    // unrecorded, and the firing still completes, so it does not run twice.
    let Some(finished_at) = finished_at else {
        return;
    };
    if let Some(started_at) = started_at {
        let record_result = std::panic::AssertUnwindSafe((task.hooks.record_outcome)(
            task.state.clone(),
            task.name,
            claim.clone(),
            started_at,
            finished_at,
            outcome,
        ))
        .catch_unwind()
        .await;
        if record_result.is_err() {
            aster_forge_logging::error!("scheduled task outcome recorder panicked");
            return;
        }
    }

    let interval = (task.interval_fn)(&task.state);
    match task
        .store
        .complete_scheduled_task(ScheduledTaskCompletion {
            claim,
            finished_at,
            interval,
        })
        .await
    {
        Ok(true) => {
            aster_forge_logging::debug!(
                decision = "completed",
                interval_ms = duration_to_u64_millis_saturating(interval),
                elapsed_ms = duration_to_u64_millis_saturating(started.elapsed()),
                "scheduled task completed"
            );
        }
        Ok(false) => {
            aster_forge_logging::warn!(
                "scheduled task claim was not completed because ownership changed"
            );
        }
        Err(error) => {
            aster_forge_logging::warn!(
                error = &error as &dyn std::error::Error,
                "failed to complete scheduled task claim"
            );
        }
    }
}

/// Logs a failed store call of a scheduled task tick, edge-triggered (#294 P3): the first of a
/// run at WARN, repeats at DEBUG. `operation` is `"ensure_catalog"` or `"claim"`.
fn log_tick_failure(
    tick_failures: &FailureEdge,
    operation: &'static str,
    error: &(dyn std::error::Error + 'static),
) {
    if tick_failures.failed() {
        aster_forge_logging::warn!(
            operation,
            error,
            "scheduled task tick failed; retrying next tick"
        );
    } else {
        aster_forge_logging::debug!(
            operation,
            error,
            "scheduled task tick failed; retrying next tick"
        );
    }
}

/// Logs the end of a scheduled task's failure run at INFO, once.
fn log_tick_recovery(tick_failures: &FailureEdge) {
    if tick_failures.recovered() {
        aster_forge_logging::info!("scheduled task store calls recovered");
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod logging_tests;
#[cfg(test)]
mod status_tests;
