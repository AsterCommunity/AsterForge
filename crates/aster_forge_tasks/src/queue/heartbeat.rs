//! Heartbeat loop for claimed background task leases.
//!
//! Product crates own the persistence update that extends a task lease, and date it from their
//! own `aster_forge_db::clock::Clock` (#404): Forge hands them the lease and its [`LeaseTtl`],
//! never a time. Forge owns the surrounding loop: interval scheduling, cooperative stop handling,
//! stale-worker detection, and transient storage-error handling.

use aster_forge_logging::Instrument;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

use crate::{LeaseTtl, TaskCoreError, TaskLease, TaskLeaseGuard};

/// Result of an authoritative lease renewal/control check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskHeartbeatOutcome {
    /// The conditional renewal matched; the lease stays valid in storage.
    Renewed,
    /// The conditional update did not match, so another worker owns the task and this
    /// worker must stop before writing any result.
    Lost,
    /// Storage reports a cancellation request; the worker stops without writing final success.
    CancellationRequested,
}

impl From<bool> for TaskHeartbeatOutcome {
    fn from(renewed: bool) -> Self {
        if renewed { Self::Renewed } else { Self::Lost }
    }
}

/// Product storage adapter used by the generic heartbeat loop.
#[async_trait::async_trait]
pub trait TaskHeartbeatStore: Send + Sync {
    /// Product error type returned by heartbeat storage operations; a failed heartbeat logs it
    /// with its source chain.
    type Error: From<TaskCoreError> + std::error::Error + Send + 'static;

    /// Attempts to persist one heartbeat renewal for the given lease: the store reads its clock
    /// and writes the heartbeat time and `lease_ttl.expires_at(now)` in one fenced update (a
    /// reading made stale by a wait for that row only shortens the lease).
    ///
    /// Returning `Ok(TaskHeartbeatOutcome::Lost)` means the conditional update did not match the current task status or
    /// processing token, so the worker must treat the lease as lost. Returning `Err(_)` is treated
    /// as a transient storage failure unless the in-memory lease guard has already timed out.
    async fn touch_task_heartbeat(
        &self,
        lease: TaskLease,
        lease_ttl: LeaseTtl,
    ) -> std::result::Result<TaskHeartbeatOutcome, Self::Error>;
}

/// Runs heartbeat updates until stopped, the persisted lease is lost, or renewal times out. Each
/// heartbeat renews the lease for `lease_ttl`, dated by the store's own clock.
pub(crate) async fn run_task_heartbeat_loop<Store>(
    store: Store,
    lease_guard: TaskLeaseGuard,
    stop_token: CancellationToken,
    interval: std::time::Duration,
    lease_ttl: LeaseTtl,
) where
    Store: TaskHeartbeatStore,
{
    let mut heartbeat = tokio::time::interval(interval);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    heartbeat.tick().await;

    loop {
        tokio::select! {
            () = stop_token.cancelled() => return,
            _ = heartbeat.tick() => {
                let result = tokio::select! {
                    () = stop_token.cancelled() => return,
                    result = store.touch_task_heartbeat(lease_guard.lease(), lease_ttl) => result,
                };

                if evaluate_heartbeat_result(&lease_guard, result).is_err() {
                    return;
                }
            }
        }
    }
}

/// Spawns a heartbeat worker with the provided interval, renewing the lease for `lease_ttl`.
pub fn spawn_task_heartbeat_with_interval<Store>(
    store: Store,
    lease_guard: TaskLeaseGuard,
    stop_token: CancellationToken,
    interval: std::time::Duration,
    lease_ttl: LeaseTtl,
) -> JoinHandle<()>
where
    Store: TaskHeartbeatStore + 'static,
{
    tokio::spawn(
        async move {
            run_task_heartbeat_loop(store, lease_guard, stop_token, interval, lease_ttl).await;
        }
        .in_current_span()
        .with_current_dispatch(),
    )
}

/// Evaluates one persisted heartbeat result and updates the in-memory lease guard.
///
/// A store failure is edge-triggered per lease (#294 P3): the first failure of a run is a WARN,
/// repeats are DEBUG, and the first renewal after it is an INFO.
///
/// # Errors
///
/// Returns an error when the heartbeat loses its lease or the store operation fails.
pub(crate) fn evaluate_heartbeat_result<Error>(
    lease_guard: &TaskLeaseGuard,
    result: std::result::Result<TaskHeartbeatOutcome, Error>,
) -> std::result::Result<(), Error>
where
    Error: From<TaskCoreError> + std::error::Error + 'static,
{
    let lease = lease_guard.lease();
    match result {
        Ok(TaskHeartbeatOutcome::Renewed) => {
            lease_guard.record_renewed();
            if lease_guard.heartbeat_failures().recovered() {
                aster_forge_logging::info!(
                    task_id = lease.task_id,
                    processing_token = lease.processing_token,
                    "background task heartbeat recovered"
                );
            }
            Ok(())
        }
        Ok(TaskHeartbeatOutcome::Lost) => {
            // The execution reports the stop (`reason = "lease_lost"`) when it sees the error.
            aster_forge_logging::debug!(
                task_id = lease.task_id,
                processing_token = lease.processing_token,
                "background task lease lost; stopping outdated worker"
            );
            Err(lease_guard.mark_lost().into())
        }
        Ok(TaskHeartbeatOutcome::CancellationRequested) => {
            Err(lease_guard.mark_cancel_requested().into())
        }
        Err(error) => {
            let error = &error as &dyn std::error::Error;
            if lease_guard.heartbeat_failures().failed() {
                aster_forge_logging::warn!(
                    task_id = lease.task_id,
                    processing_token = lease.processing_token,
                    error,
                    "background task heartbeat update failed; retrying next heartbeat"
                );
            } else {
                aster_forge_logging::debug!(
                    task_id = lease.task_id,
                    processing_token = lease.processing_token,
                    error,
                    "background task heartbeat update failed; retrying next heartbeat"
                );
            }
            lease_guard.ensure_active().map_err(Error::from)
        }
    }
}

/// Stops and awaits a heartbeat worker.
pub(crate) async fn stop_task_heartbeat(
    stop_token: CancellationToken,
    heartbeat_handle: JoinHandle<()>,
) {
    stop_token.cancel();
    if let Err(_error) = heartbeat_handle.await {
        aster_forge_logging::warn!(
            error_kind = "join_error",
            "background task heartbeat worker stopped unexpectedly"
        );
    }
}

#[cfg(test)]
mod tests;
