//! A consumer's claim of a lane's due tasks, under the lane's lock and within its quotas.

#![cfg_attr(
    not(all(test, feature = "migrations")),
    expect(
        dead_code,
        reason = "the queue handle (#695 PR 2) is the store's caller; until then only the tests are"
    )
)]

use std::num::NonZeroU32;

use aster_forge_db::lock::{LockedOne, LockingSelect as _, ensure_locked};
use aster_forge_db::transaction::with_transaction;
use aster_forge_utils::reverse_dns::ReverseDns;
use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait as _, Condition, EntityTrait as _, PaginatorTrait as _, QueryFilter as _,
    QueryOrder as _, QuerySelect as _,
};

use super::apply::{Applied, TaskChange, transition};
use super::entity::{lane, task};
use super::row::{StoredTask, status_str};
use super::{Result, TaskStore, TaskStoreError, database};
use crate::{LeaseTtl, TaskLifecycleState};

/// One claim of a lane's due tasks.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LaneClaim<'a> {
    /// The product namespace.
    pub(crate) namespace: &'a ReverseDns,
    /// The lane, whose row serializes the claims of every instance.
    pub(crate) lane: &'a str,
    /// The kinds the lane runs: its quota counts and its claims take only these.
    pub(crate) kinds: &'a [&'a str],
    /// This instance's free workers for the lane.
    pub(crate) local: u32,
    /// How many of the lane's tasks the whole cluster holds at once; `None` for no limit.
    pub(crate) cluster: Option<NonZeroU32>,
    /// The lease each claim takes.
    pub(crate) lease_ttl: LeaseTtl,
}

impl TaskStore {
    /// Claims up to `request.local` due tasks of the lane's kinds, and no more than the lane's
    /// cluster quota leaves, oldest due first: each through the executor's `Claim` (token + 1, a
    /// lease of `lease_ttl`). Returns the claimed tasks as written.
    ///
    /// One transaction: the lane's row is ensured and locked first, so the claims of every
    /// instance for this lane run one at a time; the clock is read after that lock (D1); the
    /// tasks the lane holds (a live lease) are counted against the quota; the due tasks are read
    /// and each is locked with `SKIP LOCKED` (a task another transaction holds, a heartbeat or a
    /// product's cancellation, is left for the next claim instead of stalling the lane) and
    /// claimed if the executor still finds it claimable. A task that does not decode is set
    /// aside with a WARN.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Clock`] and [`TaskStoreError::Database`]; nothing is claimed then.
    pub(crate) async fn claim(&self, request: &LaneClaim<'_>) -> Result<Vec<StoredTask>> {
        if request.local == 0 || request.kinds.is_empty() {
            return Ok(Vec::new());
        }
        with_transaction(&self.db, async |txn| {
            let lane = ensure_locked(
                txn,
                lane::Model {
                    namespace: request.namespace.as_str().to_owned(),
                    lane: request.lane.to_owned(),
                },
            )
            .await?;
            let now = self.clock.now(&lane).map_err(TaskStoreError::Clock)?;
            aster_forge_db::pause_point!("tasks_claim.lane_locked");
            let held = task::Entity::find()
                .filter(of_lane(request))
                .filter(task::Column::Status.is_in(held_statuses()))
                .filter(task::Column::LeaseExpiresAt.gt(now))
                .count(txn)
                .await
                .map_err(database)?;
            let available = available(request, held);
            if available == 0 {
                return Ok(Vec::new());
            }
            let candidates: Vec<i64> = task::Entity::find()
                .select_only()
                .column(task::Column::Id)
                .filter(of_lane(request))
                .filter(claimable(now))
                .order_by_asc(task::Column::NextRunAt)
                .order_by_asc(task::Column::Id)
                .limit(u64::from(available))
                .into_tuple()
                .all(txn)
                .await
                .map_err(database)?;
            let mut claimed = Vec::new();
            for id in candidates {
                let LockedOne::Found(row) = task::Entity::find_by_id(id)
                    .one_for_update_skip_locked(txn)
                    .await
                    .map_err(database)?
                else {
                    continue;
                };
                let task = match StoredTask::decode(row.into_row()) {
                    Ok(task) => task,
                    Err(error) => {
                        aster_forge_logging::warn!(
                            task_id = id,
                            error = &error as &dyn std::error::Error,
                            "a task that does not decode was set aside by the claim"
                        );
                        continue;
                    }
                };
                let change = TaskChange::Claim {
                    lease_ttl: request.lease_ttl,
                };
                if let Applied::Written { task, .. } =
                    transition(txn, task, &change, now, &self.instance).await?
                {
                    claimed.push(task);
                }
            }
            Ok(claimed)
        })
        .await
    }
}

/// The lane's tasks: its namespace and kinds.
fn of_lane(request: &LaneClaim<'_>) -> Condition {
    Condition::all()
        .add(task::Column::Namespace.eq(request.namespace.as_str()))
        .add(task::Column::Kind.is_in(request.kinds.iter().copied()))
}

/// The statuses whose task a worker holds: with a live lease, they count against the quota.
fn held_statuses() -> [&'static str; 2] {
    [
        status_str(TaskLifecycleState::Processing),
        status_str(TaskLifecycleState::Canceling),
    ]
}

/// The tasks a claim at `now` may take, as [`TaskState::next`](crate::TaskState::next) decides a
/// `Claim`: queued and due, or held under a lease that ended (an imported held task without a
/// lease counts as ended).
fn claimable(now: DateTime<Utc>) -> Condition {
    Condition::any()
        .add(
            Condition::all()
                .add(task::Column::Status.is_in([
                    status_str(TaskLifecycleState::Pending),
                    status_str(TaskLifecycleState::Retry),
                ]))
                .add(task::Column::NextRunAt.lte(now)),
        )
        .add(
            Condition::all()
                .add(task::Column::Status.is_in(held_statuses()))
                .add(
                    Condition::any()
                        .add(task::Column::LeaseExpiresAt.lte(now))
                        .add(task::Column::LeaseExpiresAt.is_null()),
                ),
        )
}

/// How many tasks this claim may take: the free local workers, and no more than the cluster
/// quota leaves beside the `held` ones.
fn available(request: &LaneClaim<'_>, held: u64) -> u32 {
    let Some(cluster) = request.cluster else {
        return request.local;
    };
    let held = u32::try_from(held).unwrap_or(u32::MAX);
    request.local.min(cluster.get().saturating_sub(held))
}
