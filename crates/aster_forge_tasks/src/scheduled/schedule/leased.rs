//! [`LeasedScheduledRuntimeConfig`], a leased group of scheduled runtime tasks,
//! [`ScheduledRuntimeTaskGroup`], the group product code registers its [`ScheduledTask`]s in, and
//! the run loop that supervises the group's lease.

use std::future::Future;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::reverse_dns::ReverseDns;

use aster_forge_runtime::{RuntimeLeaseDbStore, RuntimeLeaseHealth};

use super::{ScheduledPeriodicTask, ScheduledTask, run_scheduled_periodic_task};
use crate::{
    BackgroundTasks, ScheduledRunOutcome, ScheduledTaskDbStore, ScheduledTaskKey, TaskCoreError,
};

const MIN_SCHEDULED_CLAIM_TTL: Duration = Duration::from_secs(1);
// A crashed runner must not reserve a firing for longer than the longest scheduling interval.
const MAX_SCHEDULED_CLAIM_TTL: Duration = super::run::MAX_SCHEDULED_INTERVAL;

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

    /// Sets the scheduled task claim TTL (default two minutes). The inclusive range is one
    /// second to 366 days, the longest scheduling interval. Values are refused, not clamped.
    ///
    /// Build the config at startup. The runner renews every third of the TTL, so the cap bounds
    /// the wait for takeover after a crash, not the duration of a running task. The store still
    /// checks each claim and renewal: if its reading plus the TTL rounded up to microseconds
    /// exceeds `LATEST_STORABLE`, it returns `ScheduledTaskStoreError::ClaimExpiryOverflow`
    /// without writing.
    ///
    /// # Errors
    ///
    /// [`TaskCoreError::ScheduledClaimTtlTooShort`] below one second, or
    /// [`TaskCoreError::ScheduledClaimTtlTooLong`] above 366 days.
    pub fn claim_ttl(mut self, claim_ttl: Duration) -> Result<Self, TaskCoreError> {
        if claim_ttl < MIN_SCHEDULED_CLAIM_TTL {
            return Err(TaskCoreError::ScheduledClaimTtlTooShort);
        }
        if claim_ttl > MAX_SCHEDULED_CLAIM_TTL {
            return Err(TaskCoreError::ScheduledClaimTtlTooLong {
                max_secs: MAX_SCHEDULED_CLAIM_TTL.as_secs(),
            });
        }
        self.claim_ttl = claim_ttl;
        Ok(self)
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
/// for one lease acquisition: [`Self::register`] adds a scheduled task, which runs only on the
/// lease holder and coordinates each firing through the scheduled task catalog.
pub struct ScheduledRuntimeTaskGroup<'a> {
    tasks: &'a mut BackgroundTasks,
    namespace: ReverseDns,
    owner_id: RuntimeId,
    claim_ttl: Duration,
    shutdown_token: CancellationToken,
    store: ScheduledTaskDbStore,
}

impl ScheduledRuntimeTaskGroup<'_> {
    /// The group's scheduled task events (its namespace and catalog store), for the tasks
    /// domain's upkeep: `group.register(queue.upkeep(group.events(), ..))`.
    #[must_use]
    pub fn events(&self) -> crate::ScheduledEvents {
        crate::ScheduledEvents {
            namespace: self.namespace.clone(),
            store: self.store.clone(),
        }
    }

    /// Registers one scheduled task in the lease-scoped worker group: the leader runs it every
    /// interval, claiming each firing in the catalog, and records each run's outcome as the
    /// task's run status. Registration cannot fail: the name is a valid
    /// [`ScheduledTaskName`](crate::ScheduledTaskName) by construction.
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
        move |leased_shutdown_token, _lease_fence| {
            let mut tasks = BackgroundTasks::with_shutdown_token(leased_shutdown_token);
            let group_shutdown_token = tasks.shutdown_token();
            let mut group = ScheduledRuntimeTaskGroup {
                tasks: &mut tasks,
                namespace: namespace.clone(),
                owner_id: owner_id.clone(),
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
