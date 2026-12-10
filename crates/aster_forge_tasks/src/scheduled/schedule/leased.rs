//! [`LeasedScheduledRuntimeConfig`], a leased group of scheduled runtime tasks, and
//! [`ScheduledRuntimeTaskGroup`], the group product code declares its workers and scheduled
//! tasks in, and the run loop that supervises the group's lease.

use std::future::Future;
use std::marker::PhantomData;
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio_util::sync::CancellationToken;

use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::reverse_dns::ReverseDns;

use super::observed_lease_store::ObservedLeaseStore;
use super::{
    ScheduledPeriodicTask, ScheduledTaskClaim, ScheduledTaskStore, run_scheduled_periodic_task,
};
use crate::{BackgroundTasks, RecordedTaskHooks, RegisteredRuntimeTaskKind, ScheduledTaskKey};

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
    status: crate::TaskRuntimeStatus,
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
            status: crate::TaskRuntimeStatus::new(),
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

    /// The group's runner status, for the product's role health: a healthy standby is ready
    /// without owning the lease. Run the group once; its clones share this status.
    #[must_use]
    pub fn status(&self) -> crate::TaskRuntimeStatus {
        self.status.clone()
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
    let _running = status.start();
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
