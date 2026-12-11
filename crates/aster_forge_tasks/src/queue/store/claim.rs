//! A consumer's claim of a lane's due tasks, under the lane's lock and within its quotas.

#![cfg_attr(
    not(all(test, feature = "migrations")),
    expect(
        dead_code,
        reason = "the queue handle (#695 PR 2) is the store's caller; until then only the tests are"
    )
)]

use std::num::NonZeroU32;

use aster_forge_db::lock::{Locked, LockedOne, LockingSelect as _, ensure_locked};
use aster_forge_db::transaction::{InTransaction, with_transaction};
use aster_forge_utils::reverse_dns::ReverseDns;
use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait as _, Condition, EntityTrait as _, PaginatorTrait as _, QueryFilter as _,
    QueryOrder as _, QuerySelect as _,
};

use super::apply::{Applied, write_transition};
use super::entity::{lane, task};
use super::row::{StoredTask, status_str};
use super::{Result, TaskStore, TaskStoreError, database};
use crate::{LeaseTtl, TaskEvent, TaskLifecycleState};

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

/// The most tasks one claim passes over (held by another transaction, or set aside) before it
/// stops looking: a lane full of such rows ends the claim instead of scanning the whole table.
const MAX_PASSED_OVER: usize = 256;

impl TaskStore {
    /// Claims up to `request.local` due tasks of the lane's kinds, and no more than the lane's
    /// cluster quota leaves, oldest due first: each through the lifecycle's `Claim` (token + 1,
    /// a lease of `lease_ttl`). Returns the claimed tasks as written.
    ///
    /// One transaction: the lane's row is locked first (and created on the lane's first claim
    /// only, so an idle poll writes nothing), so the claims of every instance for this lane run
    /// one at a time; the clock is read after that lock (D1); the tasks the lane holds (a live
    /// lease) are counted against the quota; the due tasks are read and each is locked with
    /// `SKIP LOCKED`. A task another transaction holds (a heartbeat, a product's cancellation
    /// or fence) and a task that does not decode are passed over without taking a slot: the
    /// claim reads further due tasks instead, so a row written outside the store never starves
    /// the lane. A task that does not decode is logged at WARN the first time this store sees
    /// it.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Clock`] and [`TaskStoreError::Database`]; nothing is claimed then.
    pub(crate) async fn claim(&self, request: &LaneClaim<'_>) -> Result<Vec<StoredTask>> {
        if request.local == 0 || request.kinds.is_empty() {
            return Ok(Vec::new());
        }
        with_transaction(&self.db, async |txn| {
            let lane = lock_lane(txn, request).await?;
            let now = self.clock.now(&lane).map_err(TaskStoreError::Clock)?;
            aster_forge_db::pause_point!("tasks_claim.lane_locked");
            let held = task::Entity::find()
                .filter(of_lane(request))
                .filter(task::Column::Status.is_in(held_statuses()))
                .filter(task::Column::LeaseExpiresAt.gt(now))
                .count(txn)
                .await
                .map_err(database)?;
            let available = usize::try_from(available(request, held)).unwrap_or(usize::MAX);
            let mut claimed = Vec::new();
            let mut passed_over: Vec<i64> = Vec::new();
            while claimed.len() < available && passed_over.len() < MAX_PASSED_OVER {
                let wanted = available.saturating_sub(claimed.len());
                let candidates: Vec<i64> = task::Entity::find()
                    .select_only()
                    .column(task::Column::Id)
                    .filter(of_lane(request))
                    .filter(claimable(now))
                    .filter(task::Column::Id.is_not_in(passed_over.iter().copied()))
                    .order_by_asc(task::Column::NextRunAt)
                    .order_by_asc(task::Column::Id)
                    .limit(u64::try_from(wanted).unwrap_or(u64::MAX))
                    .into_tuple()
                    .all(txn)
                    .await
                    .map_err(database)?;
                if candidates.is_empty() {
                    break;
                }
                for id in candidates {
                    match self.claim_one(txn, id, request.lease_ttl, now).await? {
                        Some(task) => claimed.push(task),
                        None => passed_over.push(id),
                    }
                }
            }
            Ok(claimed)
        })
        .await
    }

    /// Claims the candidate `id` if no other transaction holds it, it decodes, and the lifecycle
    /// still finds it claimable; `None` passes it over.
    async fn claim_one(
        &self,
        txn: &impl InTransaction,
        id: i64,
        lease_ttl: LeaseTtl,
        now: DateTime<Utc>,
    ) -> Result<Option<StoredTask>> {
        let LockedOne::Found(row) = task::Entity::find_by_id(id)
            .one_for_update_skip_locked(txn)
            .await
            .map_err(database)?
        else {
            return Ok(None);
        };
        let task = match StoredTask::decode(row.into_row()) {
            Ok(task) => {
                self.readmit(id);
                task
            }
            Err(error) => {
                self.set_aside(id, &error);
                return Ok(None);
            }
        };
        let claim = TaskEvent::Claim { lease_ttl };
        let instance = self.instance.as_str();
        let applied = write_transition(txn, task, &claim, now, |row| {
            let started_at = row.started_at.unwrap_or(now);
            row.claimed_by = Some(instance.to_owned());
            row.processing_started_at = Some(now);
            row.last_heartbeat_at = Some(now);
            row.started_at = Some(started_at);
            vec![
                (task::Column::ClaimedBy, Expr::value(instance)),
                (task::Column::ProcessingStartedAt, Expr::value(Some(now))),
                (task::Column::LastHeartbeatAt, Expr::value(Some(now))),
                (task::Column::StartedAt, Expr::value(Some(started_at))),
            ]
        })
        .await?;
        Ok(match applied {
            Applied::Written { task, .. } => Some(task),
            Applied::Refused { .. } | Applied::Purged | Applied::Missing => None,
        })
    }
}

/// Locks the lane's row, creating it on the lane's first claim only: a poll of an existing lane
/// is one locking read and writes nothing.
async fn lock_lane<'t>(
    txn: &'t impl InTransaction,
    request: &LaneClaim<'_>,
) -> Result<Locked<'t, lane::Model>> {
    let key = (
        request.namespace.as_str().to_owned(),
        request.lane.to_owned(),
    );
    if let LockedOne::Found(lane) = lane::Entity::find_by_id(key.clone())
        .one_for_update(txn)
        .await
        .map_err(database)?
    {
        return Ok(lane);
    }
    let (namespace, lane) = key;
    Ok(ensure_locked(txn, lane::Model { namespace, lane }).await?)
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
