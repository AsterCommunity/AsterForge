//! [`LeasedScheduledRuntimeConfig`], a leased group of scheduled runtime tasks,
//! [`ScheduledRuntimeTaskGroup`], the group product code registers its [`ScheduledTask`]s in, and
//! the run loop that supervises the group's lease.

use std::future::Future;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::reverse_dns::ReverseDns;

use aster_forge_runtime::{RuntimeLeaseDbStore, RuntimeLeaseHealth};

use super::{ScheduledPeriodicTask, run_scheduled_periodic_task};
use crate::{
    BackgroundTasks, ScheduledRunOutcome, ScheduledTaskDbStore, ScheduledTaskKey, ScheduledTaskName,
};

/// One scheduled task a group runs: its name and display name in the catalog, how often it runs,
/// and its body.
///
/// The body and the interval are closures that capture what they need (the product's state, or
/// a Forge domain's stores and the configuration key it reads), so a Forge domain builds its
/// upkeep as a `ScheduledTask` of its own and the product registers it like one of its own tasks:
///
/// ```
/// use std::time::Duration;
///
/// use aster_forge_tasks::{ScheduledRunOutcome, ScheduledTask, ScheduledTaskName};
///
/// const TRASH_CLEANUP: ScheduledTaskName = ScheduledTaskName::new("trash-cleanup");
///
/// let task = ScheduledTask {
///     name: TRASH_CLEANUP,
///     display_name: "Trash cleanup",
///     interval: || Duration::from_hours(1),
///     jitter_cap: Some(Duration::from_secs(30)),
///     run: || async { ScheduledRunOutcome::Idle },
/// };
/// # let _ = task;
/// ```
pub struct ScheduledTask<Interval, Run> {
    /// The task's name: the catalog key is the group's namespace and this name.
    pub name: ScheduledTaskName,
    /// The operator-facing name, stored in the catalog for the product's admin pages.
    pub display_name: &'static str,
    /// The interval, read after every run (a configuration value the operator may change).
    pub interval: Interval,
    /// An upper bound for the positive jitter added to each wait (at most a tenth of the
    /// interval), or `None`.
    pub jitter_cap: Option<Duration>,
    /// The body: what one run did. A panic is recorded as
    /// `Failed { code: "panic", .. }` with Forge's own text, never the payload.
    pub run: Run,
}

/// Configuration for a leased group of scheduled runtime tasks.
///
/// This is the high-level entrypoint for multi-instance Aster services. Forge
/// supervises the runtime lease under the process's runtime id, creates the
/// lease-scoped [`BackgroundTasks`] group, and wires every registered scheduled
/// task into the shared catalog store, where each run's outcome is kept as the task's run status
/// ([`ScheduledTaskDbStore::statuses`]). Product code only registers its tasks (and Forge
/// domains' upkeep) through [`ScheduledRuntimeTaskGroup`].
#[derive(Clone)]
pub struct LeasedScheduledRuntimeConfig {
    status: crate::TaskRuntimeStatus,
    /// The lease's health, which the supervisor updates and `status` reads.
    lease_health: RuntimeLeaseHealth,
    namespace: ReverseDns,
    lease: aster_forge_runtime::RuntimeLeaseConfig,
    lease_store: RuntimeLeaseDbStore,
    schedule_store: ScheduledTaskDbStore,
    claim_ttl: Duration,
}

impl LeasedScheduledRuntimeConfig {
    /// Creates configuration for one leased scheduled runtime task group.
    ///
    /// `namespace` is the product's namespace in the scheduled task catalog (the namespace of
    /// every [`ScheduledTaskKey`] the group registers), a reverse-DNS constant such as
    /// `com.astercosm.drive`. `lease` is the runtime lease that elects the group's leader
    /// ([`aster_forge_runtime::RuntimeLeaseConfig`], with its TTL and intervals): its owner id,
    /// the process's runtime id generated once at startup ([`RuntimeId::generate`]) and shared
    /// with every store that records the instance (the mail outbox's `claimed_by`), also owns
    /// every scheduled task claim. The runner dates each run with the schedule store's own clock
    /// (`ScheduledTaskDbStore`'s clock).
    #[must_use]
    pub fn new(
        namespace: ReverseDns,
        lease: aster_forge_runtime::RuntimeLeaseConfig,
        lease_store: RuntimeLeaseDbStore,
        schedule_store: ScheduledTaskDbStore,
    ) -> Self {
        let lease_health = RuntimeLeaseHealth::default();
        Self {
            status: crate::TaskRuntimeStatus::observing_lease(lease_health.clone()),
            lease_health,
            namespace,
            lease,
            lease_store,
            schedule_store,
            claim_ttl: Duration::from_mins(2),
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

    /// Runs this configured leased scheduled runtime group until shutdown.
    ///
    /// `configure` registers the group's tasks; it runs again on every lease acquisition, so the
    /// tasks it builds belong to that acquisition.
    pub async fn run<ConfigureFn>(self, shutdown_token: CancellationToken, configure: ConfigureFn)
    where
        ConfigureFn: for<'a> FnMut(&mut ScheduledRuntimeTaskGroup<'a>) + Send + 'static,
    {
        run_leased_scheduled_runtime_tasks(self, shutdown_token, configure).await;
    }
}

/// Lease-scoped task group used by product registration closures.
///
/// A value of this type exists only while Forge is building the worker group
/// for one lease acquisition. Use [`Self::register`] for scheduled tasks, which coordinate each
/// firing through the scheduled task catalog, and [`Self::singleton_worker`] for workers that
/// should run only on the active owner.
pub struct ScheduledRuntimeTaskGroup<'a> {
    tasks: &'a mut BackgroundTasks,
    namespace: ReverseDns,
    owner_id: RuntimeId,
    lease_fence: aster_forge_runtime::RuntimeLeaseFence,
    claim_ttl: Duration,
    shutdown_token: CancellationToken,
    store: ScheduledTaskDbStore,
}

impl ScheduledRuntimeTaskGroup<'_> {
    /// Spawns one lease-scoped singleton worker into this group.
    pub fn singleton_worker<WorkerFn, WorkerFut>(&mut self, worker: WorkerFn)
    where
        WorkerFn: FnOnce(CancellationToken) -> WorkerFut,
        WorkerFut: Future<Output = ()> + Send + 'static,
    {
        self.tasks.push(worker(self.shutdown_token.clone()));
    }

    /// Returns a clone of the lease-scoped shutdown token.
    ///
    /// It is cancelled when the lease is lost, its local deadline passes, or the
    /// process shuts down. Long task bodies can capture it to stop early.
    #[must_use]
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
    #[must_use]
    pub fn lease_fence(&self) -> aster_forge_runtime::RuntimeLeaseFence {
        self.lease_fence.clone()
    }

    /// Registers one scheduled task in the lease-scoped worker group: the leader runs it every
    /// interval, claiming each firing in the catalog, and records each run's outcome as the
    /// task's run status. Registration cannot fail: the name is a valid
    /// [`ScheduledTaskName`] by construction.
    pub fn register<Interval, Run, RunFut>(&mut self, task: ScheduledTask<Interval, Run>)
    where
        Interval: Fn() -> Duration + Send + Sync + 'static,
        Run: Fn() -> RunFut + Send + Sync + 'static,
        RunFut: Future<Output = ScheduledRunOutcome> + Send + 'static,
    {
        let ScheduledTask {
            name,
            display_name,
            interval,
            jitter_cap,
            run,
        } = task;
        self.tasks
            .push(run_scheduled_periodic_task(ScheduledPeriodicTask {
                key: ScheduledTaskKey::new(self.namespace.clone(), name),
                display_name,
                owner_id: self.owner_id.clone(),
                claim_ttl: self.claim_ttl,
                interval,
                jitter_cap,
                shutdown_token: self.shutdown_token.clone(),
                store: self.store.clone(),
                run,
            }));
    }
}

/// Runs a lease-supervised scheduled runtime task group until shutdown.
///
/// Forge owns the lifecycle glue: runtime lease supervision, lease-scoped shutdown token
/// creation, scheduled task catalog registration, and graceful worker shutdown. Product code
/// supplies the runtime config and a closure that registers its tasks.
async fn run_leased_scheduled_runtime_tasks<ConfigureFn>(
    config: LeasedScheduledRuntimeConfig,
    shutdown_token: CancellationToken,
    mut configure: ConfigureFn,
) where
    ConfigureFn: for<'a> FnMut(&mut ScheduledRuntimeTaskGroup<'a>) + Send + 'static,
{
    let status = config.status.clone();
    let _running = status.start();
    let LeasedScheduledRuntimeConfig {
        namespace,
        lease,
        lease_store,
        lease_health,
        schedule_store,
        claim_ttl,
        ..
    } = config;
    let owner_id = lease.owner_id().clone();

    aster_forge_runtime::run_runtime_lease_supervisor(
        lease_store,
        lease,
        &lease_health,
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
                store: schedule_store.clone(),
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
