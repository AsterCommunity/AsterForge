//! Scheduled runtime task catalog and runner primitives.
//!
//! A scheduled task is a product-owned runtime job with a stable name and interval. Forge keeps
//! the reusable coordination contract here: products register catalog entries, a store atomically
//! claims due firings, and the runner records one panic-protected execution before advancing the
//! next due timestamp. Concrete persistence is supplied by another crate, typically
//! `aster_forge_db`.

use std::future::Future;
use std::marker::PhantomData;
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::FutureExt;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::runtime::panic_payload_message;
use crate::{
    BackgroundTaskDispatchBackoff, BackgroundTaskDispatchIteration, BackgroundTaskDispatchTrigger,
    BackgroundTasks, RecordedTaskHooks, RegisteredRuntimeTaskKind, periodic_sleep_duration,
};

/// One scheduled runtime task entry registered by a product runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduledTaskCatalogEntry<'a> {
    /// Product namespace.
    pub namespace: &'a str,
    /// Stable task wire name.
    pub task_name: &'a str,
    /// Operator-facing display name.
    pub display_name: &'a str,
    /// First due timestamp used when inserting a new catalog row.
    pub first_run_at: DateTime<Utc>,
}

/// Request to atomically claim one due scheduled task firing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduledTaskClaimRequest<'a> {
    /// Product namespace.
    pub namespace: &'a str,
    /// Stable task wire name.
    pub task_name: &'a str,
    /// Process-unique runtime owner id.
    pub owner_id: &'a str,
    /// Current timestamp.
    pub now: DateTime<Utc>,
    /// Claim TTL. Another runtime may reclaim after this duration.
    pub claim_ttl: Duration,
}

/// Claimed scheduled task firing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledTaskClaim {
    /// Stable row identifier.
    pub task_id: String,
    /// Product namespace.
    pub namespace: String,
    /// Stable task wire name.
    pub task_name: String,
    /// Runtime owner id that owns this claim.
    pub owner_id: String,
    /// Due timestamp that was claimed.
    pub scheduled_at: DateTime<Utc>,
    /// Claim acquisition timestamp.
    pub claimed_at: DateTime<Utc>,
    /// Claim expiry timestamp.
    pub claim_expires_at: DateTime<Utc>,
}

/// Completion update for a claimed scheduled task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledTaskCompletion {
    /// Claimed firing to complete.
    pub claim: ScheduledTaskClaim,
    /// Runtime completion timestamp.
    pub finished_at: DateTime<Utc>,
    /// Next due timestamp after this completion.
    pub next_run_at: DateTime<Utc>,
}

/// Renewal update for a claim whose task body is still running.
///
/// The store must apply the same ownership predicate as completion (task id,
/// owner id, and claim acquisition timestamp), so a renewal can never revive a
/// claim another runtime has already reclaimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduledTaskClaimRenewal<'a> {
    /// Owned claim to renew.
    pub claim: &'a ScheduledTaskClaim,
    /// Renewal timestamp.
    pub now: DateTime<Utc>,
    /// Fresh claim TTL applied from `now`.
    pub claim_ttl: Duration,
}

/// Persistence contract used by scheduled task runners.
#[async_trait::async_trait]
pub trait ScheduledTaskStore: Clone + Send + Sync + 'static {
    /// Store error type.
    type Error: std::fmt::Display + Send + Sync + 'static;

    /// Ensures one scheduled task is present in the catalog.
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
    /// The store must apply the completion ownership predicate (task id,
    /// owner id and claim acquisition timestamp) so a claim another runtime
    /// has taken over is never cleared. Returns whether the claim was released.
    async fn release_scheduled_task_claim(
        &self,
        claim: &ScheduledTaskClaim,
        now: DateTime<Utc>,
    ) -> std::result::Result<bool, Self::Error>;

    /// Completes a claimed firing and advances the next due timestamp.
    async fn complete_scheduled_task(
        &self,
        completion: ScheduledTaskCompletion,
    ) -> std::result::Result<bool, Self::Error>;
}

/// Configuration for one scheduled periodic runtime task worker.
pub struct ScheduledPeriodicTask<Name, State, Store, IntervalFn, TaskFn, PanicFn, RecordFn> {
    /// Product task identifier.
    pub name: Name,
    /// Product namespace.
    pub namespace: &'static str,
    /// Stable task wire name.
    pub task_name: &'static str,
    /// Operator-facing display name.
    pub display_name: &'static str,
    /// Process-unique runtime owner id.
    pub owner_id: String,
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
    /// Scheduled task store.
    pub store: Store,
    /// Product callbacks for execution, panic conversion, and recording.
    pub hooks: RecordedTaskHooks<TaskFn, PanicFn, RecordFn>,
}

/// Configuration for a leased group of scheduled runtime tasks.
///
/// This is the high-level entrypoint for multi-instance Aster services. Forge
/// generates the process owner id, supervises the runtime lease, creates the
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
    namespace: &'static str,
    lease_id: String,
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
    pub fn new<RecordFut>(
        namespace: &'static str,
        lease_id: impl Into<String>,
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
            lease_id: lease_id.into(),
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
        let owner_id = aster_forge_runtime::new_runtime_lease_owner_id();
        let lease_config =
            aster_forge_runtime::RuntimeLeaseConfig::new(self.lease_id, owner_id.clone())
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
    namespace: &'static str,
    owner_id: String,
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
    namespace: &'static str,
    owner_id: String,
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
    /// to `aster_forge_db::runtime_lease::check_runtime_lease_fence` inside the
    /// transaction that commits them; a stale former leader's transaction is
    /// then rejected. The group is rebuilt on every acquisition, so the fence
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
        self.tasks
            .push(run_scheduled_periodic_task(ScheduledPeriodicTask {
                name,
                namespace: self.namespace,
                task_name: name.as_str(),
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
    /// Registers a scheduled task whose interval backs off while it finds no work.
    ///
    /// `activity` classifies each outcome. An active firing schedules the next one after
    /// `base_interval_fn`; each consecutive idle firing doubles the wait up to
    /// `idle_max_interval_fn`; a failed or panicked firing waits `max(base, 5 s)`. An idle outcome
    /// that reports when known work becomes due
    /// ([`BackgroundTaskDispatchIteration::with_next_due_at`]) wakes up by then, never earlier
    /// than the base interval. The same wait is written as the catalog row's next due time, so a
    /// standby that takes over the lease keeps the cadence. These are the semantics of
    /// [`crate::run_dispatch_worker`]'s backoff, applied to a catalog-coordinated task.
    ///
    /// Use it for pollers of low-frequency work, such as a mail outbox dispatcher.
    pub fn scheduled_with_idle_backoff<BaseFn, MaxFn, ActivityFn, TaskFn, TaskFut, RecordFut>(
        &mut self,
        name: Name,
        base_interval_fn: BaseFn,
        idle_max_interval_fn: MaxFn,
        jitter_cap: Option<Duration>,
        task_fn: TaskFn,
        activity: ActivityFn,
    ) where
        BaseFn: Fn(&State) -> Duration + Send + Sync + 'static,
        MaxFn: Fn(&State) -> Duration + Send + Sync + 'static,
        ActivityFn: Fn(&Outcome) -> BackgroundTaskDispatchIteration + Send + Sync + 'static,
        TaskFn: Fn(State) -> TaskFut + Send + Sync + 'static,
        TaskFut: Future<Output = Outcome> + Send + 'static,
        RecordFn:
            Fn(State, Name, ScheduledTaskClaim, DateTime<Utc>, DateTime<Utc>, Outcome) -> RecordFut,
        RecordFut: Future<Output = ()> + Send + 'static,
    {
        let task = ScheduledPeriodicTask {
            name,
            namespace: self.namespace,
            task_name: name.as_str(),
            display_name: name.display_name(),
            owner_id: self.owner_id.clone(),
            claim_ttl: self.claim_ttl,
            interval_fn: (),
            jitter_cap,
            shutdown_token: self.shutdown_token.clone(),
            state: self.state.clone(),
            store: self.store.clone(),
            hooks: RecordedTaskHooks::new(
                task_fn,
                self.panic_outcome.clone(),
                self.record_outcome.clone(),
            ),
        };
        let policy = IdleBackoffInterval {
            base_interval_fn,
            idle_max_interval_fn,
            activity,
            backoff: None,
        };
        self.tasks.push(run_scheduled_task_loop(task, policy));
    }
}

/// When a policy reads the interval of a completed firing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum IntervalTiming {
    /// After the outcome is recorded, so a configuration change made meanwhile applies at once;
    /// the local wait starts then.
    AfterRecord,
    /// When the body finishes, so an absolute due-time hint is measured from the moment it was
    /// observed; the local wait starts then.
    AtFinish,
}

/// How a scheduled task worker chooses the wait after each firing.
///
/// The interval is read once per firing and used for both the catalog row's next due time and
/// the local wait, so the two never disagree.
trait ScheduleIntervalPolicy<State, Outcome>: Send {
    const TIMING: IntervalTiming;

    /// Observes a completed firing; `None` means the body panicked.
    fn observe(&mut self, state: &State, outcome: Option<&Outcome>);

    /// The interval measured from `start`.
    fn interval_from(&self, state: &State, start: tokio::time::Instant) -> Duration;

    /// Whether positive jitter may be added to the interval.
    fn allows_jitter(&self) -> bool {
        true
    }
}

/// The product-configured interval, unchanged by outcomes.
struct FixedInterval<IntervalFn>(IntervalFn);

impl<State, Outcome, IntervalFn> ScheduleIntervalPolicy<State, Outcome>
    for FixedInterval<IntervalFn>
where
    IntervalFn: Fn(&State) -> Duration + Send,
{
    const TIMING: IntervalTiming = IntervalTiming::AfterRecord;

    fn observe(&mut self, _state: &State, _outcome: Option<&Outcome>) {}

    fn interval_from(&self, state: &State, _start: tokio::time::Instant) -> Duration {
        (self.0)(state)
    }
}

/// [`BackgroundTaskDispatchBackoff`] driven by the classified outcome of each firing.
struct IdleBackoffInterval<BaseFn, MaxFn, ActivityFn> {
    base_interval_fn: BaseFn,
    idle_max_interval_fn: MaxFn,
    activity: ActivityFn,
    backoff: Option<BackgroundTaskDispatchBackoff>,
}

impl<State, Outcome, BaseFn, MaxFn, ActivityFn> ScheduleIntervalPolicy<State, Outcome>
    for IdleBackoffInterval<BaseFn, MaxFn, ActivityFn>
where
    BaseFn: Fn(&State) -> Duration + Send,
    MaxFn: Fn(&State) -> Duration + Send,
    ActivityFn: Fn(&Outcome) -> BackgroundTaskDispatchIteration + Send,
{
    const TIMING: IntervalTiming = IntervalTiming::AtFinish;

    fn observe(&mut self, state: &State, outcome: Option<&Outcome>) {
        let base = (self.base_interval_fn)(state);
        let max = (self.idle_max_interval_fn)(state);
        let iteration = outcome.map_or_else(BackgroundTaskDispatchIteration::failed, |outcome| {
            (self.activity)(outcome)
        });
        self.backoff
            .get_or_insert_with(|| BackgroundTaskDispatchBackoff::new(base, max))
            .record_iteration(BackgroundTaskDispatchTrigger::Timer, iteration, base, max);
    }

    fn interval_from(&self, state: &State, start: tokio::time::Instant) -> Duration {
        let base = (self.base_interval_fn)(state);
        let max = (self.idle_max_interval_fn)(state);
        self.backoff
            .map_or(base, |backoff| backoff.wait_from(start, base, max))
    }

    /// A due-time hint is a deadline, so jitter is not added on top of it.
    fn allows_jitter(&self) -> bool {
        !self.backoff.is_some_and(|backoff| backoff.has_due_hint())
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
                namespace,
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
    let ScheduledPeriodicTask {
        name,
        namespace,
        task_name,
        display_name,
        owner_id,
        claim_ttl,
        interval_fn,
        jitter_cap,
        shutdown_token,
        state,
        store,
        hooks,
    } = task;
    run_scheduled_task_loop(
        ScheduledPeriodicTask {
            name,
            namespace,
            task_name,
            display_name,
            owner_id,
            claim_ttl,
            interval_fn: (),
            jitter_cap,
            shutdown_token,
            state,
            store,
            hooks,
        },
        FixedInterval(interval_fn),
    )
    .await;
}

async fn run_scheduled_task_loop<
    Name,
    State,
    Store,
    TaskFn,
    TaskFut,
    PanicFn,
    RecordFn,
    RecordFut,
    Outcome,
    Policy,
>(
    task: ScheduledPeriodicTask<Name, State, Store, (), TaskFn, PanicFn, RecordFn>,
    mut policy: Policy,
) where
    Name: Copy + Send + 'static,
    State: Clone + Send + Sync + 'static,
    Store: ScheduledTaskStore,
    TaskFn: Fn(State) -> TaskFut + Send + Sync + 'static,
    TaskFut: Future<Output = Outcome> + Send + 'static,
    PanicFn: Fn(String) -> Outcome + Send + Sync + 'static,
    RecordFn: Fn(State, Name, ScheduledTaskClaim, DateTime<Utc>, DateTime<Utc>, Outcome) -> RecordFut
        + Send
        + Sync
        + 'static,
    RecordFut: Future<Output = ()> + Send + 'static,
    Outcome: Send + 'static,
    Policy: ScheduleIntervalPolicy<State, Outcome>,
{
    if task.shutdown_token.is_cancelled() {
        return;
    }

    let mut fired = run_scheduled_periodic_iteration(&task, &mut policy)
        .instrument(tracing::info_span!("bg_task", task.name = task.task_name))
        .await;

    loop {
        // Wait the interval that was written to the catalog, from where it was measured.
        let (start, interval) = fired.unwrap_or_else(|| {
            let now = tokio::time::Instant::now();
            (now, policy.interval_from(&task.state, now))
        });
        let wait = if policy.allows_jitter() {
            periodic_sleep_duration(interval, task.jitter_cap)
        } else {
            interval
        };
        tokio::select! {
            biased;
            () = task.shutdown_token.cancelled() => break,
            () = tokio::time::sleep_until(start + wait) => {}
        }

        if task.shutdown_token.is_cancelled() {
            break;
        }

        fired = run_scheduled_periodic_iteration(&task, &mut policy)
            .instrument(tracing::info_span!("bg_task", task.name = task.task_name))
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
                    now: Utc::now(),
                    claim_ttl,
                };
                let result = tokio::select! {
                    () = stop_token.cancelled() => return,
                    result = store.renew_scheduled_task_claim(renewal) => result,
                };

                match result {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::warn!(
                            task.name = claim.task_name,
                            "scheduled task claim lost; stopping claim renewal"
                        );
                        return;
                    }
                    Err(error) => {
                        tracing::warn!(
                            task.name = claim.task_name,
                            error = %error,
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
    TaskFn,
    TaskFut,
    PanicFn,
    RecordFn,
    RecordFut,
    Outcome,
    Policy,
>(
    task: &ScheduledPeriodicTask<Name, State, Store, (), TaskFn, PanicFn, RecordFn>,
    policy: &mut Policy,
) -> Option<(tokio::time::Instant, Duration)>
where
    Name: Copy + Send + 'static,
    State: Clone + Send + Sync + 'static,
    Store: ScheduledTaskStore,
    Policy: ScheduleIntervalPolicy<State, Outcome>,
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
    let now = Utc::now();
    if let Err(error) = task
        .store
        .ensure_scheduled_task(ScheduledTaskCatalogEntry {
            namespace: task.namespace,
            task_name: task.task_name,
            display_name: task.display_name,
            first_run_at: now,
        })
        .await
    {
        tracing::warn!(
            task.name = task.task_name,
            error = %error,
            "failed to ensure scheduled task catalog row"
        );
        return None;
    }

    // The runtime may have been cancelled (lease deadline or shutdown) while
    // the catalog row was being ensured; do not take a claim it cannot run.
    if task.shutdown_token.is_cancelled() {
        return None;
    }

    let claim = match task
        .store
        .claim_scheduled_task(ScheduledTaskClaimRequest {
            namespace: task.namespace,
            task_name: task.task_name,
            owner_id: &task.owner_id,
            now,
            claim_ttl: task.claim_ttl,
        })
        .await
    {
        Ok(Some(claim)) => claim,
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(
                task.name = task.task_name,
                error = %error,
                "failed to claim scheduled task"
            );
            return None;
        }
    };

    // The claim call may have outlived the lease's local deadline (or the
    // process began shutting down). Do not start the body then; give the
    // firing back so the next leader can claim it without waiting for the
    // claim to expire.
    if task.shutdown_token.is_cancelled() {
        match task
            .store
            .release_scheduled_task_claim(&claim, Utc::now())
            .await
        {
            Ok(true) => tracing::info!(
                task.name = task.task_name,
                "scheduled task claimed after its runtime was cancelled; claim released"
            ),
            Ok(false) => tracing::warn!(
                task.name = task.task_name,
                "scheduled task claim was not released because ownership changed"
            ),
            Err(error) => tracing::warn!(
                task.name = task.task_name,
                error = %error,
                "failed to release a scheduled task claim; it expires after its TTL"
            ),
        }
        return None;
    }

    let renewal_stop = task.shutdown_token.child_token();
    let renewal_handle = tokio::spawn(run_scheduled_claim_renewal_loop(
        task.store.clone(),
        claim.clone(),
        task.claim_ttl,
        scheduled_claim_renew_interval(task.claim_ttl),
        renewal_stop.clone(),
    ));

    let started_at = Utc::now();
    let outcome = match std::panic::AssertUnwindSafe((task.hooks.task_fn)(task.state.clone()))
        .catch_unwind()
        .await
    {
        Ok(outcome) => {
            policy.observe(&task.state, Some(&outcome));
            outcome
        }
        Err(panic) => {
            let panic_message = panic_payload_message(&panic);
            tracing::error!(
                task.name = task.task_name,
                "scheduled task panicked: {panic_message}"
            );
            policy.observe(&task.state, None);
            (task.hooks.panic_outcome)(panic_message)
        }
    };
    let finished_at = Utc::now();
    let finished = tokio::time::Instant::now();
    // One reading of the interval per firing, for both the catalog due time and the local wait.
    let at_finish = (Policy::TIMING == IntervalTiming::AtFinish)
        .then(|| (finished, policy.interval_from(&task.state, finished)));

    renewal_stop.cancel();
    if let Err(error) = renewal_handle.await {
        tracing::warn!(
            task.name = task.task_name,
            error = %error,
            "scheduled task claim renewal worker stopped unexpectedly"
        );
    }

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
    if let Err(panic) = record_result {
        let panic_message = panic_payload_message(&panic);
        tracing::error!(
            task.name = task.task_name,
            "scheduled task outcome recorder panicked: {panic_message}"
        );
        return at_finish;
    }

    let (start, interval) = at_finish.unwrap_or_else(|| {
        let now = tokio::time::Instant::now();
        (now, policy.interval_from(&task.state, now))
    });
    let Some(next_run_at) = next_scheduled_run_at(finished_at, interval) else {
        tracing::warn!(
            task.name = task.task_name,
            "scheduled task interval overflowed while computing next run"
        );
        return Some((start, interval));
    };

    match task
        .store
        .complete_scheduled_task(ScheduledTaskCompletion {
            claim,
            finished_at,
            next_run_at,
        })
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!(
                task.name = task.task_name,
                "scheduled task claim was not completed because ownership changed"
            );
        }
        Err(error) => {
            tracing::warn!(
                task.name = task.task_name,
                error = %error,
                "failed to complete scheduled task claim"
            );
        }
    }
    Some((start, interval))
}

/// Computes the next run timestamp after a completed scheduled task firing.
#[must_use]
pub fn next_scheduled_run_at(
    finished_at: DateTime<Utc>,
    interval: Duration,
) -> Option<DateTime<Utc>> {
    let interval = chrono::Duration::from_std(interval).ok()?;
    finished_at.checked_add_signed(interval)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use chrono::{TimeZone, Utc};
    use tokio_util::sync::CancellationToken;

    use super::{
        LeasedScheduledRuntimeConfig, ScheduledPeriodicTask, ScheduledRuntimeTaskGroup,
        ScheduledTaskCatalogEntry, ScheduledTaskClaim, ScheduledTaskClaimRequest,
        ScheduledTaskCompletion, ScheduledTaskStore, next_scheduled_run_at,
        run_scheduled_claim_renewal_loop, run_scheduled_periodic_task,
        scheduled_claim_renew_interval,
    };
    use crate::{RecordedTaskHooks, RegisteredRuntimeTaskKind};

    #[derive(Clone)]
    struct MemoryScheduleStore {
        calls: Arc<AtomicUsize>,
        completions: Arc<AtomicUsize>,
        renewals: Arc<AtomicUsize>,
        renewal_script: Arc<Mutex<std::collections::VecDeque<Result<bool, String>>>>,
        /// Cancelled while a claim is in flight, like a lease deadline passing mid-claim.
        cancel_during_claim: Arc<Mutex<Option<CancellationToken>>>,
        /// Cancelled while the catalog row is being ensured.
        cancel_during_ensure: Arc<Mutex<Option<CancellationToken>>>,
        /// Claims released because their body never started.
        released_claims: Arc<Mutex<Vec<ScheduledTaskClaim>>>,
    }

    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "The scheduled task interval callback receives shared state by reference; this fixture uses unit state."
    )]
    fn test_interval(_: &()) -> std::time::Duration {
        std::time::Duration::from_mins(1)
    }

    #[derive(Clone)]
    struct AlwaysAcquireLeaseStore {
        acquired: Arc<AtomicUsize>,
        released: Arc<AtomicUsize>,
    }

    impl AlwaysAcquireLeaseStore {
        fn new() -> Self {
            Self {
                acquired: Arc::new(AtomicUsize::new(0)),
                released: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    #[async_trait]
    impl aster_forge_runtime::RuntimeLeaseStore for AlwaysAcquireLeaseStore {
        type Error = String;

        async fn try_acquire(
            &self,
            _claim: aster_forge_runtime::RuntimeLeaseClaim<'_>,
        ) -> Result<aster_forge_runtime::RuntimeLeaseAcquire, Self::Error> {
            let generation = self.acquired.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(aster_forge_runtime::RuntimeLeaseAcquire::Acquired {
                generation: i64::try_from(generation).unwrap(),
            })
        }

        async fn renew(
            &self,
            _fence: &aster_forge_runtime::RuntimeLeaseFence,
            _now: chrono::DateTime<Utc>,
            _expires_at: chrono::DateTime<Utc>,
        ) -> Result<bool, Self::Error> {
            Ok(true)
        }

        async fn release(
            &self,
            _fence: &aster_forge_runtime::RuntimeLeaseFence,
            _now: chrono::DateTime<Utc>,
        ) -> Result<(), Self::Error> {
            self.released.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum TestRuntimeTask {
        Cleanup,
    }

    impl RegisteredRuntimeTaskKind for TestRuntimeTask {
        fn as_str(self) -> &'static str {
            "cleanup"
        }

        fn display_name(self) -> &'static str {
            "Cleanup"
        }

        fn from_wire_value(value: &str) -> Option<Self> {
            (value == "cleanup").then_some(Self::Cleanup)
        }
    }

    #[async_trait]
    impl ScheduledTaskStore for MemoryScheduleStore {
        type Error = String;

        async fn ensure_scheduled_task(
            &self,
            entry: ScheduledTaskCatalogEntry<'_>,
        ) -> Result<(), Self::Error> {
            assert_eq!(entry.namespace, "aster_test");
            assert_eq!(entry.task_name, "cleanup");
            if let Some(token) = self
                .cancel_during_ensure
                .lock()
                .expect("ensure hook should lock")
                .take()
            {
                token.cancel();
            }
            Ok(())
        }

        async fn claim_scheduled_task(
            &self,
            request: ScheduledTaskClaimRequest<'_>,
        ) -> Result<Option<ScheduledTaskClaim>, Self::Error> {
            if self.calls.fetch_add(1, Ordering::SeqCst) > 0 {
                return Ok(None);
            }
            if let Some(token) = self
                .cancel_during_claim
                .lock()
                .expect("claim hook should lock")
                .take()
            {
                token.cancel();
            }
            Ok(Some(ScheduledTaskClaim {
                task_id: "aster_test:cleanup".to_string(),
                namespace: request.namespace.to_string(),
                task_name: request.task_name.to_string(),
                owner_id: request.owner_id.to_string(),
                scheduled_at: request.now,
                claimed_at: request.now,
                claim_expires_at: request.now,
            }))
        }

        async fn renew_scheduled_task_claim(
            &self,
            renewal: super::ScheduledTaskClaimRenewal<'_>,
        ) -> Result<bool, Self::Error> {
            assert_eq!(renewal.claim.task_name, "cleanup");
            assert!(!renewal.claim_ttl.is_zero());
            self.renewals.fetch_add(1, Ordering::SeqCst);
            let scripted = self
                .renewal_script
                .lock()
                .expect("renewal script should lock")
                .pop_front();
            scripted.unwrap_or(Ok(true))
        }

        async fn release_scheduled_task_claim(
            &self,
            claim: &ScheduledTaskClaim,
            _now: chrono::DateTime<Utc>,
        ) -> Result<bool, Self::Error> {
            self.released_claims
                .lock()
                .expect("released claims should lock")
                .push(claim.clone());
            Ok(true)
        }

        async fn complete_scheduled_task(
            &self,
            completion: ScheduledTaskCompletion,
        ) -> Result<bool, Self::Error> {
            assert_eq!(completion.claim.task_name, "cleanup");
            assert!(completion.next_run_at >= completion.finished_at);
            self.completions.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }
    }

    fn memory_store() -> MemoryScheduleStore {
        MemoryScheduleStore {
            calls: Arc::new(AtomicUsize::new(0)),
            completions: Arc::new(AtomicUsize::new(0)),
            renewals: Arc::new(AtomicUsize::new(0)),
            renewal_script: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            cancel_during_claim: Arc::new(Mutex::new(None)),
            cancel_during_ensure: Arc::new(Mutex::new(None)),
            released_claims: Arc::new(Mutex::new(Vec::new())),
        }
    }

    #[tokio::test]
    async fn no_claim_is_taken_when_the_runtime_is_cancelled_during_catalog_ensure() {
        let shutdown = CancellationToken::new();
        let store = memory_store();
        *store
            .cancel_during_ensure
            .lock()
            .expect("ensure hook should lock") = Some(shutdown.clone());
        let claims = store.calls.clone();
        let ran = Arc::new(AtomicUsize::new(0));
        let ran_for_task = ran.clone();

        run_scheduled_periodic_task(ScheduledPeriodicTask {
            name: "cleanup",
            namespace: "aster_test",
            task_name: "cleanup",
            display_name: "Cleanup",
            owner_id: "runtime-a".to_string(),
            claim_ttl: std::time::Duration::from_secs(30),
            interval_fn: test_interval,
            jitter_cap: None,
            shutdown_token: shutdown.clone(),
            state: (),
            store,
            hooks: RecordedTaskHooks::new(
                move |()| {
                    let ran = ran_for_task.clone();
                    async move {
                        ran.fetch_add(1, Ordering::SeqCst);
                        "ok"
                    }
                },
                |_| "panic",
                |(), _name: &str, _claim, _started_at, _finished_at, _outcome| async {},
            ),
        })
        .await;

        assert_eq!(
            claims.load(Ordering::SeqCst),
            0,
            "no claim after cancellation"
        );
        assert_eq!(ran.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn scheduled_body_does_not_start_when_the_runtime_is_cancelled_during_the_claim() {
        let shutdown = CancellationToken::new();
        let store = memory_store();
        *store
            .cancel_during_claim
            .lock()
            .expect("claim hook should lock") = Some(shutdown.clone());
        let completions = store.completions.clone();
        let renewals = store.renewals.clone();
        let released = store.released_claims.clone();
        let ran = Arc::new(AtomicUsize::new(0));
        let recorded = Arc::new(AtomicUsize::new(0));
        let ran_for_task = ran.clone();
        let recorded_for_hook = recorded.clone();

        run_scheduled_periodic_task(ScheduledPeriodicTask {
            name: "cleanup",
            namespace: "aster_test",
            task_name: "cleanup",
            display_name: "Cleanup",
            owner_id: "runtime-a".to_string(),
            claim_ttl: std::time::Duration::from_secs(30),
            interval_fn: test_interval,
            jitter_cap: None,
            shutdown_token: shutdown.clone(),
            state: (),
            store,
            hooks: RecordedTaskHooks::new(
                move |()| {
                    let ran = ran_for_task.clone();
                    async move {
                        ran.fetch_add(1, Ordering::SeqCst);
                        "ok"
                    }
                },
                |_| "panic",
                move |(), _name: &str, _claim, _started_at, _finished_at, _outcome| {
                    let recorded = recorded_for_hook.clone();
                    async move {
                        recorded.fetch_add(1, Ordering::SeqCst);
                    }
                },
            ),
        })
        .await;

        assert_eq!(
            ran.load(Ordering::SeqCst),
            0,
            "no new work after cancellation"
        );
        assert_eq!(recorded.load(Ordering::SeqCst), 0);
        assert_eq!(renewals.load(Ordering::SeqCst), 0);
        assert_eq!(
            completions.load(Ordering::SeqCst),
            0,
            "the firing is not completed, so next_run_at does not advance"
        );
        let released = released.lock().expect("released claims should lock");
        assert_eq!(released.len(), 1, "the unstarted claim is released");
        assert_eq!(released[0].owner_id, "runtime-a");
    }

    #[tokio::test]
    async fn scheduled_periodic_task_claims_records_and_completes_one_due_run() {
        let shutdown = CancellationToken::new();
        let ran = Arc::new(AtomicUsize::new(0));
        let recorded = Arc::new(AtomicUsize::new(0));
        let store = memory_store();
        let completions = store.completions.clone();
        let ran_for_task = ran.clone();
        let recorded_for_hook = recorded.clone();
        let shutdown_for_hook = shutdown.clone();

        run_scheduled_periodic_task(ScheduledPeriodicTask {
            name: "cleanup",
            namespace: "aster_test",
            task_name: "cleanup",
            display_name: "Cleanup",
            owner_id: "runtime-a".to_string(),
            claim_ttl: std::time::Duration::from_secs(30),
            interval_fn: test_interval,
            jitter_cap: None,
            shutdown_token: shutdown.clone(),
            state: (),
            store,
            hooks: RecordedTaskHooks::new(
                move |()| {
                    let ran = ran_for_task.clone();
                    async move {
                        ran.fetch_add(1, Ordering::SeqCst);
                        "ok"
                    }
                },
                |_| "panic",
                move |(),
                      _name: &str,
                      claim: ScheduledTaskClaim,
                      _started_at,
                      _finished_at,
                      outcome| {
                    let recorded = recorded_for_hook.clone();
                    let shutdown = shutdown_for_hook.clone();
                    async move {
                        assert_eq!(claim.task_name, "cleanup");
                        assert_eq!(outcome, "ok");
                        recorded.fetch_add(1, Ordering::SeqCst);
                        shutdown.cancel();
                    }
                },
            ),
        })
        .await;

        assert_eq!(ran.load(Ordering::SeqCst), 1);
        assert_eq!(recorded.load(Ordering::SeqCst), 1);
        assert_eq!(completions.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn scheduled_periodic_task_records_panic_outcome_and_completes_claim() {
        let shutdown = CancellationToken::new();
        let store = memory_store();
        let completions = store.completions.clone();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_for_hook = recorded.clone();
        let shutdown_for_hook = shutdown.clone();

        run_scheduled_periodic_task(ScheduledPeriodicTask {
            name: "cleanup",
            namespace: "aster_test",
            task_name: "cleanup",
            display_name: "Cleanup",
            owner_id: "runtime-a".to_string(),
            claim_ttl: std::time::Duration::from_secs(30),
            interval_fn: test_interval,
            jitter_cap: None,
            shutdown_token: shutdown.clone(),
            state: (),
            store,
            hooks: RecordedTaskHooks::new(
                move |()| async move {
                    panic!("scheduled body failed");
                    #[expect(
                        unreachable_code,
                        reason = "The test intentionally panics to exercise scheduled-task failure handling."
                    )]
                    "ok".to_string()
                },
                |message| format!("panic:{message}"),
                move |(), _name, _claim, _started_at, _finished_at, outcome| {
                    let recorded = recorded_for_hook.clone();
                    let shutdown = shutdown_for_hook.clone();
                    async move {
                        recorded
                            .lock()
                            .expect("recorded outcomes should lock")
                            .push(outcome);
                        shutdown.cancel();
                    }
                },
            ),
        })
        .await;

        assert_eq!(
            recorded
                .lock()
                .expect("recorded outcomes should lock")
                .as_slice(),
            ["panic:scheduled body failed"]
        );
        assert_eq!(completions.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn scheduled_periodic_task_does_not_complete_claim_when_recorder_panics() {
        let shutdown = CancellationToken::new();
        let store = memory_store();
        let completions = store.completions.clone();

        run_scheduled_periodic_task(ScheduledPeriodicTask {
            name: "cleanup",
            namespace: "aster_test",
            task_name: "cleanup",
            display_name: "Cleanup",
            owner_id: "runtime-a".to_string(),
            claim_ttl: std::time::Duration::from_secs(30),
            interval_fn: test_interval,
            jitter_cap: None,
            shutdown_token: shutdown.clone(),
            state: (),
            store,
            hooks: RecordedTaskHooks::new(
                move |()| {
                    let shutdown = shutdown.clone();
                    async move {
                        shutdown.cancel();
                        "ok"
                    }
                },
                |_| "panic",
                move |(), _name, _claim, _started_at, _finished_at, _outcome| async move {
                    panic!("record failed");
                },
            ),
        })
        .await;

        assert_eq!(completions.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn leased_scheduled_runtime_group_runs_worker_and_scheduled_task() {
        let lease_store = AlwaysAcquireLeaseStore::new();
        let acquired = lease_store.acquired.clone();
        let released = lease_store.released.clone();
        let schedule_store = memory_store();
        let completions = schedule_store.completions.clone();
        let worker_runs = Arc::new(AtomicUsize::new(0));
        let scheduled_runs = Arc::new(AtomicUsize::new(0));
        let recorded_runs = Arc::new(AtomicUsize::new(0));
        let shutdown = CancellationToken::new();
        let status = crate::TaskRuntimeStatus::default();
        let config = LeasedScheduledRuntimeConfig::new(
            "aster_test",
            "aster_test.background",
            lease_store,
            schedule_store,
            (),
            |_| "panic",
            {
                let recorded_runs = recorded_runs.clone();
                let shutdown = shutdown.clone();
                move |(), _name, claim: ScheduledTaskClaim, _started_at, _finished_at, outcome| {
                    let recorded_runs = recorded_runs.clone();
                    let shutdown = shutdown.clone();
                    async move {
                        assert_eq!(claim.task_name, "cleanup");
                        assert_eq!(outcome, "ok");
                        recorded_runs.fetch_add(1, Ordering::SeqCst);
                        shutdown.cancel();
                    }
                }
            },
        )
        .status(status.clone())
        .claim_ttl(std::time::Duration::from_secs(30))
        .lease_ttl(std::time::Duration::from_secs(30))
        .lease_renew_interval(std::time::Duration::from_secs(10))
        .lease_standby_retry_interval(std::time::Duration::from_secs(5));
        let worker_runs_for_group = worker_runs.clone();
        let scheduled_runs_for_group = scheduled_runs.clone();
        let fences = Arc::new(Mutex::new(Vec::new()));
        let fences_for_group = fences.clone();

        config
            .run(
                shutdown.clone(),
                move |group: &mut ScheduledRuntimeTaskGroup<
                    '_,
                    TestRuntimeTask,
                    (),
                    _,
                    _,
                    _,
                    &'static str,
                >| {
                    fences_for_group
                        .lock()
                        .expect("fences should lock")
                        .push(group.lease_fence());
                    let worker_runs = worker_runs_for_group.clone();
                    group.singleton_worker(move |shutdown_token, ()| async move {
                        worker_runs.fetch_add(1, Ordering::SeqCst);
                        shutdown_token.cancelled().await;
                    });
                    let scheduled_runs = scheduled_runs_for_group.clone();
                    group.scheduled(TestRuntimeTask::Cleanup, test_interval, None, move |()| {
                        let scheduled_runs = scheduled_runs.clone();
                        async move {
                            scheduled_runs.fetch_add(1, Ordering::SeqCst);
                            "ok"
                        }
                    });
                },
            )
            .await;

        assert!(!status.is_running());
        assert!(!status.ready());

        assert_eq!(acquired.load(Ordering::SeqCst), 1);
        assert_eq!(released.load(Ordering::SeqCst), 1);
        let fences = fences.lock().expect("fences should lock");
        assert_eq!(fences.len(), 1);
        assert_eq!(fences[0].lease_id, "aster_test.background");
        assert_eq!(fences[0].generation, 1);
        assert!(fences[0].owner_id.starts_with("runtime-"));
        assert_eq!(worker_runs.load(Ordering::SeqCst), 1);
        assert_eq!(scheduled_runs.load(Ordering::SeqCst), 1);
        assert_eq!(recorded_runs.load(Ordering::SeqCst), 1);
        assert_eq!(completions.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn next_scheduled_run_at_adds_interval() {
        let finished_at = Utc.with_ymd_and_hms(2026, 6, 26, 1, 2, 3).unwrap();
        assert_eq!(
            next_scheduled_run_at(finished_at, std::time::Duration::from_mins(1)),
            Some(Utc.with_ymd_and_hms(2026, 6, 26, 1, 3, 3).unwrap())
        );
    }

    fn test_claim() -> ScheduledTaskClaim {
        let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
        ScheduledTaskClaim {
            task_id: "aster_test:cleanup".to_string(),
            namespace: "aster_test".to_string(),
            task_name: "cleanup".to_string(),
            owner_id: "runtime-a".to_string(),
            scheduled_at: now,
            claimed_at: now,
            claim_expires_at: now,
        }
    }

    #[test]
    fn claim_renew_interval_is_one_third_of_ttl_with_floor() {
        assert_eq!(
            scheduled_claim_renew_interval(std::time::Duration::from_mins(2)),
            std::time::Duration::from_secs(40)
        );
        assert_eq!(
            scheduled_claim_renew_interval(std::time::Duration::from_millis(30)),
            std::time::Duration::from_millis(10)
        );
        // A zero TTL never reaches the store, but the interval must not panic.
        assert_eq!(
            scheduled_claim_renew_interval(std::time::Duration::ZERO),
            std::time::Duration::from_millis(10)
        );
    }

    #[tokio::test]
    async fn claim_renewal_loop_renews_until_stopped() {
        let store = memory_store();
        let renewals = store.renewals.clone();
        let stop = CancellationToken::new();

        let handle = tokio::spawn(run_scheduled_claim_renewal_loop(
            store,
            test_claim(),
            std::time::Duration::from_secs(30),
            std::time::Duration::from_millis(1),
            stop.clone(),
        ));

        while renewals.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        stop.cancel();
        handle.await.expect("renewal loop should stop cleanly");
        assert!(renewals.load(Ordering::SeqCst) >= 1);
    }

    #[tokio::test]
    async fn claim_renewal_loop_stops_when_claim_is_lost() {
        let store = memory_store();
        store
            .renewal_script
            .lock()
            .expect("renewal script should lock")
            .push_back(Ok(false));
        let renewals = store.renewals.clone();

        // Ok(false) means the ownership predicate no longer matches: the loop
        // must stop on its own instead of hammering a reclaimed row.
        run_scheduled_claim_renewal_loop(
            store,
            test_claim(),
            std::time::Duration::from_secs(30),
            std::time::Duration::from_millis(1),
            CancellationToken::new(),
        )
        .await;

        assert_eq!(renewals.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn claim_renewal_loop_retries_after_transient_errors() {
        let store = memory_store();
        {
            let mut script = store
                .renewal_script
                .lock()
                .expect("renewal script should lock");
            script.push_back(Err("database temporarily unavailable".to_string()));
            script.push_back(Err("database temporarily unavailable".to_string()));
        }
        let renewals = store.renewals.clone();
        let stop = CancellationToken::new();

        let handle = tokio::spawn(run_scheduled_claim_renewal_loop(
            store,
            test_claim(),
            std::time::Duration::from_secs(30),
            std::time::Duration::from_millis(1),
            stop.clone(),
        ));

        while renewals.load(Ordering::SeqCst) < 3 {
            tokio::task::yield_now().await;
        }
        stop.cancel();
        handle.await.expect("renewal loop should stop cleanly");
        assert!(renewals.load(Ordering::SeqCst) >= 3);
    }

    #[tokio::test]
    async fn scheduled_periodic_task_renews_claim_while_task_body_runs() {
        let shutdown = CancellationToken::new();
        let store = memory_store();
        let renewals = store.renewals.clone();
        let completions = store.completions.clone();
        let renewals_for_task = renewals.clone();
        let shutdown_for_hook = shutdown.clone();

        run_scheduled_periodic_task(ScheduledPeriodicTask {
            name: "cleanup",
            namespace: "aster_test",
            task_name: "cleanup",
            display_name: "Cleanup",
            owner_id: "runtime-a".to_string(),
            // 30ms TTL derives a 10ms renewal interval, so a body that waits for
            // two renewals provably outlives the original claim window.
            claim_ttl: std::time::Duration::from_millis(30),
            interval_fn: test_interval,
            jitter_cap: None,
            shutdown_token: shutdown.clone(),
            state: (),
            store,
            hooks: RecordedTaskHooks::new(
                move |()| {
                    let renewals = renewals_for_task.clone();
                    async move {
                        tokio::time::timeout(std::time::Duration::from_secs(5), async move {
                            while renewals.load(Ordering::SeqCst) < 2 {
                                tokio::task::yield_now().await;
                            }
                        })
                        .await
                        .expect("claim should be renewed while the task body runs");
                        "ok"
                    }
                },
                |_| "panic",
                move |(), _name, _claim, _started_at, _finished_at, _outcome| {
                    let shutdown = shutdown_for_hook.clone();
                    async move {
                        shutdown.cancel();
                    }
                },
            ),
        })
        .await;

        assert_eq!(completions.load(Ordering::SeqCst), 1);
        let renewed = renewals.load(Ordering::SeqCst);
        assert!(renewed >= 2);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            renewals.load(Ordering::SeqCst),
            renewed,
            "renewal loop must stop before the claim is completed"
        );
    }

    mod idle_backoff {
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        use async_trait::async_trait;
        use chrono::Utc;
        use tokio_util::sync::CancellationToken;

        use super::super::{
            FixedInterval, IdleBackoffInterval, ScheduleIntervalPolicy, ScheduledPeriodicTask,
            ScheduledTaskCatalogEntry, ScheduledTaskClaim, ScheduledTaskClaimRenewal,
            ScheduledTaskClaimRequest, ScheduledTaskCompletion, ScheduledTaskStore,
            run_scheduled_task_loop,
        };
        use crate::{BackgroundTaskDispatchIteration, RecordedTaskHooks};

        const BASE: Duration = Duration::from_secs(5);
        const MAX: Duration = Duration::from_mins(1);

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum Activity {
            Busy,
            Idle,
            IdleDueIn(Duration),
            /// An absolute due instant observed inside the body.
            IdleDueAt(tokio::time::Instant),
            Failed,
        }

        fn classify(activity: &Activity) -> BackgroundTaskDispatchIteration {
            match activity {
                Activity::Busy => BackgroundTaskDispatchIteration::active(),
                Activity::Idle => BackgroundTaskDispatchIteration::idle(),
                Activity::IdleDueIn(due) => {
                    // Observed now: the instant the hint becomes due.
                    BackgroundTaskDispatchIteration::idle()
                        .with_next_due_at(Some(tokio::time::Instant::now() + *due))
                }
                Activity::IdleDueAt(due) => {
                    BackgroundTaskDispatchIteration::idle().with_next_due_at(Some(*due))
                }
                Activity::Failed => BackgroundTaskDispatchIteration::failed(),
            }
        }

        #[expect(
            clippy::trivially_copy_pass_by_ref,
            reason = "Interval callbacks receive shared state by reference; the fixture uses unit state."
        )]
        fn base(_: &()) -> Duration {
            BASE
        }

        #[expect(
            clippy::trivially_copy_pass_by_ref,
            reason = "Interval callbacks receive shared state by reference; the fixture uses unit state."
        )]
        fn max(_: &()) -> Duration {
            MAX
        }

        type TestPolicy = IdleBackoffInterval<
            fn(&()) -> Duration,
            fn(&()) -> Duration,
            fn(&Activity) -> BackgroundTaskDispatchIteration,
        >;

        fn idle_policy() -> TestPolicy {
            IdleBackoffInterval {
                base_interval_fn: base,
                idle_max_interval_fn: max,
                activity: classify,
                backoff: None,
            }
        }

        fn after(
            policy: &mut impl ScheduleIntervalPolicy<(), Activity>,
            outcome: Option<Activity>,
        ) -> Duration {
            policy.observe(&(), outcome.as_ref());
            policy.interval_from(&(), tokio::time::Instant::now())
        }

        // Paused time: the hint instant and the measurement share one clock reading.
        #[tokio::test(start_paused = true)]
        async fn idle_firings_double_up_to_the_cap_and_activity_resets() {
            let mut policy = idle_policy();
            assert_eq!(
                policy.interval_from(&(), tokio::time::Instant::now()),
                BASE,
                "before the first firing"
            );
            let waits: Vec<_> = [
                Activity::Idle,
                Activity::Idle,
                Activity::Idle,
                Activity::Idle,
                Activity::Idle,
                Activity::Busy,
                Activity::Idle,
            ]
            .into_iter()
            .map(|activity| after(&mut policy, Some(activity)))
            .collect();
            assert_eq!(
                waits,
                [
                    Duration::from_secs(10),
                    Duration::from_secs(20),
                    Duration::from_secs(40),
                    MAX,
                    MAX,
                    BASE,
                    Duration::from_secs(10),
                ]
            );
        }

        // Paused time: the hint instant and the measurement share one clock reading.
        #[tokio::test(start_paused = true)]
        async fn failures_and_panics_wait_the_error_floor_and_reset_the_backoff() {
            let mut policy = idle_policy();
            after(&mut policy, Some(Activity::Idle));
            after(&mut policy, Some(Activity::Idle));
            assert_eq!(after(&mut policy, Some(Activity::Failed)), BASE);
            assert_eq!(
                after(&mut policy, Some(Activity::Idle)),
                Duration::from_secs(10)
            );
            assert_eq!(
                after(&mut policy, None),
                BASE,
                "a panic counts as a failure"
            );
        }

        // Paused time: the hint instant and the measurement share one clock reading.
        #[tokio::test(start_paused = true)]
        async fn a_reported_due_time_shortens_the_idle_wait_but_never_below_base() {
            let mut policy = idle_policy();
            for _ in 0..4 {
                after(&mut policy, Some(Activity::Idle));
            }
            assert_eq!(policy.interval_from(&(), tokio::time::Instant::now()), MAX);
            let due = Duration::from_secs(17);
            assert_eq!(after(&mut policy, Some(Activity::IdleDueIn(due))), due);
            // One step before, at and after the base interval.
            for (hint, expected) in [
                (Duration::from_millis(4_999), BASE),
                (BASE, BASE),
                (
                    BASE + Duration::from_millis(1),
                    BASE + Duration::from_millis(1),
                ),
                (Duration::ZERO, BASE),
            ] {
                assert_eq!(
                    after(&mut policy, Some(Activity::IdleDueIn(hint))),
                    expected
                );
            }
            // A due time beyond the current backoff does not extend it.
            let mut fresh = idle_policy();
            assert_eq!(
                after(
                    &mut fresh,
                    Some(Activity::IdleDueIn(Duration::from_hours(1)))
                ),
                Duration::from_secs(10)
            );
            // The hint applies to one wait only.
            assert_eq!(
                after(&mut fresh, Some(Activity::Idle)),
                Duration::from_secs(20)
            );
        }

        // Paused time: the hint instant and the measurement share one clock reading.
        #[tokio::test(start_paused = true)]
        async fn fixed_interval_ignores_outcomes() {
            let mut fixed = FixedInterval(base);
            for outcome in [Some(Activity::Idle), Some(Activity::Failed), None] {
                assert_eq!(after(&mut fixed, outcome), BASE);
            }
        }

        /// Always claims; records the next-due offset of every completion and when it claimed.
        #[derive(Clone, Default)]
        struct RecordingStore {
            offsets: Arc<Mutex<Vec<Duration>>>,
            claimed_at: Arc<Mutex<Vec<tokio::time::Instant>>>,
        }

        #[async_trait]
        impl ScheduledTaskStore for RecordingStore {
            type Error = String;

            async fn ensure_scheduled_task(
                &self,
                _entry: ScheduledTaskCatalogEntry<'_>,
            ) -> Result<(), Self::Error> {
                Ok(())
            }

            async fn claim_scheduled_task(
                &self,
                request: ScheduledTaskClaimRequest<'_>,
            ) -> Result<Option<ScheduledTaskClaim>, Self::Error> {
                self.claimed_at
                    .lock()
                    .unwrap()
                    .push(tokio::time::Instant::now());
                Ok(Some(ScheduledTaskClaim {
                    task_id: "aster_test:mail".to_string(),
                    namespace: request.namespace.to_string(),
                    task_name: request.task_name.to_string(),
                    owner_id: request.owner_id.to_string(),
                    scheduled_at: request.now,
                    claimed_at: request.now,
                    claim_expires_at: request.now,
                }))
            }

            async fn renew_scheduled_task_claim(
                &self,
                _renewal: ScheduledTaskClaimRenewal<'_>,
            ) -> Result<bool, Self::Error> {
                Ok(true)
            }

            async fn release_scheduled_task_claim(
                &self,
                _claim: &ScheduledTaskClaim,
                _now: chrono::DateTime<Utc>,
            ) -> Result<bool, Self::Error> {
                Ok(true)
            }

            async fn complete_scheduled_task(
                &self,
                completion: ScheduledTaskCompletion,
            ) -> Result<bool, Self::Error> {
                let offset = (completion.next_run_at - completion.finished_at)
                    .to_std()
                    .expect("next run is after the finish");
                self.offsets.lock().unwrap().push(offset);
                Ok(true)
            }
        }

        /// The backoff drives both the local sleep and the catalog row's next due time.
        #[tokio::test(start_paused = true)]
        async fn the_loop_writes_the_backoff_into_the_catalog() {
            let store = RecordingStore::default();
            let script = Arc::new(Mutex::new(VecDeque::from([
                Activity::Idle,
                Activity::Idle,
                Activity::Busy,
                Activity::IdleDueIn(Duration::from_secs(7)),
                Activity::Failed,
            ])));
            let shutdown = CancellationToken::new();
            let task = ScheduledPeriodicTask {
                name: (),
                namespace: "aster_test",
                task_name: "mail",
                display_name: "Mail",
                owner_id: "runtime-a".to_string(),
                claim_ttl: Duration::from_secs(30),
                interval_fn: (),
                jitter_cap: None,
                shutdown_token: shutdown.clone(),
                state: (),
                store: store.clone(),
                hooks: RecordedTaskHooks::new(
                    {
                        let script = script.clone();
                        let shutdown = shutdown.clone();
                        move |()| {
                            let next = script.lock().unwrap().pop_front();
                            if script.lock().unwrap().is_empty() {
                                shutdown.cancel();
                            }
                            async move { next.unwrap_or(Activity::Idle) }
                        }
                    },
                    |_panic: String| Activity::Failed,
                    |(), (), _claim, _started, _finished, _outcome: Activity| async {},
                ),
            };
            run_scheduled_task_loop(task, idle_policy()).await;
            assert_eq!(
                *store.offsets.lock().unwrap(),
                [
                    Duration::from_secs(10),
                    Duration::from_secs(20),
                    BASE,
                    Duration::from_secs(7),
                    BASE,
                ]
            );
        }

        /// A due instant observed inside the body keeps its origin: time the body spends after
        /// observing it does not push the next attempt later.
        #[tokio::test(start_paused = true)]
        async fn a_hint_observed_inside_the_body_keeps_its_deadline() {
            let store = RecordingStore::default();
            let shutdown = CancellationToken::new();
            let fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let task = ScheduledPeriodicTask {
                name: (),
                namespace: "aster_test",
                task_name: "mail",
                display_name: "Mail",
                owner_id: "runtime-a".to_string(),
                claim_ttl: Duration::from_secs(30),
                interval_fn: (),
                jitter_cap: None,
                shutdown_token: shutdown.clone(),
                state: (),
                store: store.clone(),
                hooks: RecordedTaskHooks::new(
                    {
                        let fired = fired.clone();
                        let shutdown = shutdown.clone();
                        move |()| {
                            let first =
                                fired.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
                            if !first {
                                shutdown.cancel();
                            }
                            async move {
                                if !first {
                                    return Activity::Busy;
                                }
                                // The query sees the next row due in 10 s, then the body works
                                // for 3 s more before returning.
                                let due = tokio::time::Instant::now() + Duration::from_secs(10);
                                tokio::time::sleep(Duration::from_secs(3)).await;
                                Activity::IdleDueAt(due)
                            }
                        }
                    },
                    |_panic: String| Activity::Failed,
                    |(), (), _claim, _started, _finished, _outcome: Activity| async {},
                ),
            };
            run_scheduled_task_loop(task, idle_policy()).await;
            let claimed_at = store.claimed_at.lock().unwrap().clone();
            assert_eq!(claimed_at.len(), 2);
            assert_eq!(claimed_at[1] - claimed_at[0], Duration::from_secs(10));
            assert_eq!(
                store.offsets.lock().unwrap()[0],
                Duration::from_secs(7),
                "the catalog due time is the same instant, measured from the end of the body"
            );
        }

        /// A fixed interval is read after the outcome is recorded, so a change made by the
        /// recorder applies to both the catalog and the local wait right away.
        #[tokio::test(start_paused = true)]
        async fn a_fixed_interval_reads_the_configuration_after_recording() {
            use std::sync::atomic::{AtomicU64, Ordering};

            let interval_secs = Arc::new(AtomicU64::new(60));
            let store = RecordingStore::default();
            let fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let shutdown = CancellationToken::new();
            let task = ScheduledPeriodicTask {
                name: (),
                namespace: "aster_test",
                task_name: "mail",
                display_name: "Mail",
                owner_id: "runtime-a".to_string(),
                claim_ttl: Duration::from_secs(30),
                interval_fn: (),
                jitter_cap: None,
                shutdown_token: shutdown.clone(),
                state: interval_secs.clone(),
                store: store.clone(),
                hooks: RecordedTaskHooks::new(
                    {
                        let fired = fired.clone();
                        let shutdown = shutdown.clone();
                        move |_state: Arc<AtomicU64>| {
                            if fired.fetch_add(1, Ordering::SeqCst) > 0 {
                                shutdown.cancel();
                            }
                            async { Activity::Busy }
                        }
                    },
                    |_panic: String| Activity::Failed,
                    |state: Arc<AtomicU64>, (), _claim, _started, _finished, _outcome: Activity| async move {
                        // The operator shortens the interval while the outcome is recorded.
                        state.store(5, Ordering::SeqCst);
                    },
                ),
            };
            let policy = FixedInterval(|state: &Arc<AtomicU64>| {
                Duration::from_secs(state.load(Ordering::SeqCst))
            });
            run_scheduled_task_loop(task, policy).await;
            let claimed_at = store.claimed_at.lock().unwrap().clone();
            assert_eq!(claimed_at.len(), 2);
            assert_eq!(claimed_at[1] - claimed_at[0], Duration::from_secs(5));
            assert_eq!(store.offsets.lock().unwrap()[0], Duration::from_secs(5));
        }

        /// A configuration change while the outcome is recorded does not split the catalog due
        /// time from the local wake-up: both use the interval read once after the body.
        #[tokio::test(start_paused = true)]
        async fn the_local_wait_reuses_the_interval_written_to_the_catalog() {
            use std::sync::atomic::{AtomicU64, Ordering};

            let base_secs = Arc::new(AtomicU64::new(5));
            let store = RecordingStore::default();
            let script = Arc::new(Mutex::new(VecDeque::from([Activity::Busy, Activity::Busy])));
            let shutdown = CancellationToken::new();
            let task = ScheduledPeriodicTask {
                name: (),
                namespace: "aster_test",
                task_name: "mail",
                display_name: "Mail",
                owner_id: "runtime-a".to_string(),
                claim_ttl: Duration::from_secs(30),
                interval_fn: (),
                jitter_cap: None,
                shutdown_token: shutdown.clone(),
                state: base_secs.clone(),
                store: store.clone(),
                hooks: RecordedTaskHooks::new(
                    {
                        let script = script.clone();
                        let shutdown = shutdown.clone();
                        move |_state: Arc<AtomicU64>| {
                            let next = script.lock().unwrap().pop_front();
                            if script.lock().unwrap().is_empty() {
                                shutdown.cancel();
                            }
                            async move { next.unwrap_or(Activity::Idle) }
                        }
                    },
                    |_panic: String| Activity::Failed,
                    |state: Arc<AtomicU64>, (), _claim, _started, _finished, _outcome: Activity| async move {
                        // The operator raises the base interval while the outcome is recorded.
                        state.store(60, Ordering::SeqCst);
                    },
                ),
            };
            let policy = IdleBackoffInterval {
                base_interval_fn: |state: &Arc<AtomicU64>| {
                    Duration::from_secs(state.load(Ordering::SeqCst))
                },
                idle_max_interval_fn: |_: &Arc<AtomicU64>| Duration::from_mins(10),
                activity: classify,
                backoff: None,
            };
            run_scheduled_task_loop(task, policy).await;
            let claimed_at = store.claimed_at.lock().unwrap().clone();
            assert_eq!(claimed_at.len(), 2);
            assert_eq!(claimed_at[1] - claimed_at[0], Duration::from_secs(5));
            assert_eq!(
                store.offsets.lock().unwrap()[0],
                Duration::from_secs(5),
                "the catalog got the same interval"
            );
        }

        /// A due-time hint is a deadline from the end of the body: a slow outcome recorder and
        /// jitter must not push the next attempt past it.
        #[tokio::test(start_paused = true)]
        async fn a_hinted_wait_ignores_recorder_time_and_jitter() {
            let store = RecordingStore::default();
            let script = Arc::new(Mutex::new(VecDeque::from([
                Activity::IdleDueIn(Duration::from_secs(7)),
                Activity::Idle,
                Activity::Busy,
            ])));
            let shutdown = CancellationToken::new();
            let task = ScheduledPeriodicTask {
                name: (),
                namespace: "aster_test",
                task_name: "mail",
                display_name: "Mail",
                owner_id: "runtime-a".to_string(),
                claim_ttl: Duration::from_secs(30),
                interval_fn: (),
                jitter_cap: Some(Duration::from_secs(1)),
                shutdown_token: shutdown.clone(),
                state: (),
                store: store.clone(),
                hooks: RecordedTaskHooks::new(
                    {
                        let script = script.clone();
                        let shutdown = shutdown.clone();
                        move |()| {
                            let next = script.lock().unwrap().pop_front();
                            if script.lock().unwrap().is_empty() {
                                shutdown.cancel();
                            }
                            async move { next.unwrap_or(Activity::Idle) }
                        }
                    },
                    |_panic: String| Activity::Failed,
                    |(), (), _claim, _started, _finished, _outcome: Activity| async {
                        tokio::time::sleep(Duration::from_secs(3)).await;
                    },
                ),
            };
            run_scheduled_task_loop(task, idle_policy()).await;
            let claimed_at = store.claimed_at.lock().unwrap().clone();
            assert_eq!(claimed_at.len(), 3);
            assert_eq!(
                claimed_at[1] - claimed_at[0],
                Duration::from_secs(7),
                "exactly the hint: no recorder time, no jitter"
            );
            // Without a hint the backoff (20 s after the second idle firing) is measured from
            // the end of the body as well; jitter adds at most the 1 s cap.
            let unhinted = claimed_at[2] - claimed_at[1];
            assert!(
                unhinted >= Duration::from_secs(20) && unhinted <= Duration::from_secs(21),
                "{unhinted:?}"
            );
        }
    }
}

struct ObservedLeaseStore<S> {
    inner: S,
    status: Option<crate::TaskRuntimeStatus>,
}

/// Marks the scheduler unavailable when a renewal future is dropped before it
/// returns (the supervisor abandons a renewal at the lease's local deadline).
struct UnsettledRenewal<'a>(Option<&'a crate::TaskRuntimeStatus>);

impl Drop for UnsettledRenewal<'_> {
    fn drop(&mut self) {
        if let Some(status) = self.0 {
            status.observe_available(false);
        }
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;
    use aster_forge_runtime::{RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseStore};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct StandbyStore {
        fail: AtomicBool,
        stall_renewal: AtomicBool,
    }
    #[async_trait::async_trait]
    impl RuntimeLeaseStore for StandbyStore {
        type Error = String;
        async fn try_acquire(
            &self,
            _: RuntimeLeaseClaim<'_>,
        ) -> Result<RuntimeLeaseAcquire, String> {
            if self.fail.load(Ordering::Acquire) {
                Err("database unavailable".to_string())
            } else {
                Ok(RuntimeLeaseAcquire::Standby { owner: None })
            }
        }
        async fn renew(
            &self,
            _: &aster_forge_runtime::RuntimeLeaseFence,
            _: DateTime<Utc>,
            _: DateTime<Utc>,
        ) -> Result<bool, String> {
            if self.stall_renewal.load(Ordering::Acquire) {
                std::future::pending::<()>().await;
            }
            Ok(false)
        }
        async fn release(
            &self,
            _: &aster_forge_runtime::RuntimeLeaseFence,
            _: DateTime<Utc>,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn healthy_standby_is_ready_and_errors_loss_or_exit_are_not() {
        let status = crate::TaskRuntimeStatus::default();
        let running = status.start();
        let store = ObservedLeaseStore {
            inner: StandbyStore {
                fail: AtomicBool::new(true),
                stall_renewal: AtomicBool::new(false),
            },
            status: Some(status.clone()),
        };
        let now = Utc::now();
        let claim = RuntimeLeaseClaim {
            lease_id: "scheduler",
            owner_id: "standby",
            now,
            expires_at: now + chrono::Duration::seconds(30),
        };
        assert!(store.try_acquire(claim).await.is_err());
        assert!(!status.ready());
        store.inner.fail.store(false, Ordering::Release);
        assert!(matches!(
            store.try_acquire(claim).await.unwrap(),
            RuntimeLeaseAcquire::Standby { .. }
        ));
        assert!(status.ready());
        let fence = aster_forge_runtime::RuntimeLeaseFence {
            lease_id: "scheduler".to_string(),
            owner_id: "standby".to_string(),
            generation: 1,
        };
        assert!(!store.renew(&fence, now, now).await.unwrap());
        assert!(!status.ready());
        store.try_acquire(claim).await.unwrap();
        assert!(status.ready());

        // A renewal abandoned at the local deadline clears readiness until the
        // next acquisition attempt reports a healthy store again.
        store.inner.stall_renewal.store(true, Ordering::Release);
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(1),
                store.renew(&fence, now, now)
            )
            .await
            .is_err(),
            "the renewal stalls"
        );
        assert!(!status.ready());
        store.try_acquire(claim).await.unwrap();
        assert!(status.ready());

        drop(running);
        assert!(!status.ready());
    }
}

#[async_trait::async_trait]
impl<S: aster_forge_runtime::RuntimeLeaseStore> aster_forge_runtime::RuntimeLeaseStore
    for ObservedLeaseStore<S>
{
    type Error = S::Error;
    async fn try_acquire(
        &self,
        claim: aster_forge_runtime::RuntimeLeaseClaim<'_>,
    ) -> Result<aster_forge_runtime::RuntimeLeaseAcquire, Self::Error> {
        let result = self.inner.try_acquire(claim).await;
        if let Some(status) = &self.status {
            status.observe_available(result.is_ok());
        }
        result
    }
    async fn renew(
        &self,
        fence: &aster_forge_runtime::RuntimeLeaseFence,
        now: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) -> Result<bool, Self::Error> {
        let mut unsettled = UnsettledRenewal(self.status.as_ref());
        let result = self.inner.renew(fence, now, expires_at).await;
        unsettled.0 = None;
        if let Some(status) = &self.status {
            status.observe_available(matches!(result, Ok(true)));
        }
        result
    }
    async fn release(
        &self,
        fence: &aster_forge_runtime::RuntimeLeaseFence,
        now: DateTime<Utc>,
    ) -> Result<(), Self::Error> {
        self.inner.release(fence, now).await
    }
}
