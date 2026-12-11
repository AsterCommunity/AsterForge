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
use aster_forge_db::retry::RetryConfig;
use aster_forge_db::transaction::{
    Attempt, InTransaction, with_transaction, with_transaction_retrying,
};
use aster_forge_utils::reverse_dns::ReverseDns;
use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait as _, Condition, EntityTrait as _, PaginatorTrait as _, QueryFilter as _,
    QueryOrder as _, QuerySelect as _,
};

use super::apply::{Applied, write_transition};
use super::entity::{lane, task};
use super::row::{StoredTask, decodable, status_str};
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

/// The most tasks one claim or purge passes over because another transaction holds them before it
/// stops looking: a lane full of held rows ends the claim instead of scanning the whole table.
pub(super) const MAX_PASSED_OVER: usize = 256;

/// Candidates read per statement, at least: a claim that passes over some reads the next page
/// after the last one it read (keyset order), never a list of ids.
pub(super) const CANDIDATE_PAGE: usize = 32;

/// What one claim transaction found.
enum LaneClaimed {
    /// The tasks it claimed.
    Tasks(Vec<StoredTask>),
    /// The lane has no row yet: it is created in a transaction of its own, then the claim runs
    /// again.
    LaneMissing,
}

impl TaskStore {
    /// Claims up to `request.local` due tasks of the lane's kinds, and no more than the lane's
    /// cluster quota leaves, oldest due first: each through the lifecycle's `Claim` (token + 1,
    /// a lease of `lease_ttl`). Returns the claimed tasks as written.
    ///
    /// One transaction, run again after a deadlock or a serialization failure: the lane's row is
    /// locked first, so the claims of every instance for this lane run one at a time; the clock
    /// is read after that lock (D1); the tasks the lane holds (a live lease) are counted against
    /// the quota; the due tasks are read and each is locked with `SKIP LOCKED`. A lane without
    /// a row yet gets one in a short transaction of its own ([`Self::ensure_lane`]), and the
    /// claim runs again: on `MySQL` a locking read of a missing key takes a gap lock, and two
    /// first claims inserting the row in that same transaction would deadlock.
    ///
    /// The candidates are read in pages in `(next_run_at, id)` order, each page after the last row
    /// of the one before (keyset), so passing over a task binds nothing. Only rows the store can
    /// decode are candidates ([`decodable`]): a row written outside the store is never in the
    /// way, and once repaired in place the next claim takes it. A task another transaction holds
    /// (a heartbeat, a product's cancellation or fence) is passed over without taking a slot, at
    /// most 256 per claim.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Clock`] and [`TaskStoreError::Database`]; nothing is claimed then.
    pub(crate) async fn claim(&self, request: &LaneClaim<'_>) -> Result<Vec<StoredTask>> {
        if request.local == 0 || request.kinds.is_empty() {
            return Ok(Vec::new());
        }
        if let LaneClaimed::Tasks(tasks) = self.claim_in_lane(request).await? {
            return Ok(tasks);
        }
        self.ensure_lane(request.namespace, request.lane).await?;
        // A lane deleted again in between claims nothing this time.
        Ok(match self.claim_in_lane(request).await? {
            LaneClaimed::Tasks(tasks) => tasks,
            LaneClaimed::LaneMissing => Vec::new(),
        })
    }

    /// Creates the row of `lane` unless it exists, in a short transaction of its own: at a
    /// consumer's start for each lane it declares, and by a claim that found none.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Database`].
    pub(crate) async fn ensure_lane(&self, namespace: &ReverseDns, lane: &str) -> Result<()> {
        let row = lane::Model {
            namespace: namespace.as_str().to_owned(),
            lane: lane.to_owned(),
        };
        with_transaction(&self.db, async |txn| {
            ensure_locked(txn, row).await.map(drop)?;
            Ok(())
        })
        .await
    }

    /// One claim transaction, run again after a deadlock or a serialization failure.
    async fn claim_in_lane(&self, request: &LaneClaim<'_>) -> Result<LaneClaimed> {
        with_transaction_retrying(
            &self.db,
            &RetryConfig::deadlock(),
            |Attempt { txn, .. }| Box::pin(self.claim_in(txn, request)),
            TaskStoreError::is_retryable,
        )
        .await
    }

    async fn claim_in(
        &self,
        txn: &impl InTransaction,
        request: &LaneClaim<'_>,
    ) -> Result<LaneClaimed> {
        let key = (
            request.namespace.as_str().to_owned(),
            request.lane.to_owned(),
        );
        let LockedOne::Found(lane) = lane::Entity::find_by_id(key)
            .one_for_update(txn)
            .await
            .map_err(database)?
        else {
            aster_forge_db::pause_point!("tasks_claim.lane_absent");
            return Ok(LaneClaimed::LaneMissing);
        };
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
        let mut after: Option<(DateTime<Utc>, i64)> = None;
        let mut passed_over: usize = 0;
        let mut claimed = Vec::new();
        while claimed.len() < available && passed_over < MAX_PASSED_OVER {
            let wanted = available.saturating_sub(claimed.len());
            let mut page = task::Entity::find()
                .select_only()
                .column(task::Column::NextRunAt)
                .column(task::Column::Id)
                .filter(of_lane(request))
                .filter(claimable(now))
                .filter(decodable());
            if let Some((next_run_at, id)) = after {
                page = page.filter(
                    Condition::any()
                        .add(task::Column::NextRunAt.gt(next_run_at))
                        .add(
                            Condition::all()
                                .add(task::Column::NextRunAt.eq(next_run_at))
                                .add(task::Column::Id.gt(id)),
                        ),
                );
            }
            let candidates: Vec<(DateTime<Utc>, i64)> = page
                .order_by_asc(task::Column::NextRunAt)
                .order_by_asc(task::Column::Id)
                .limit(u64::try_from(wanted.max(CANDIDATE_PAGE)).unwrap_or(u64::MAX))
                .into_tuple()
                .all(txn)
                .await
                .map_err(database)?;
            if candidates.is_empty() {
                break;
            }
            for (next_run_at, id) in candidates {
                if claimed.len() >= available {
                    break;
                }
                after = Some((next_run_at, id));
                if !self
                    .claim_one(txn, id, request.lease_ttl, now, &mut claimed)
                    .await?
                {
                    passed_over = passed_over.saturating_add(1);
                }
            }
        }
        Ok(LaneClaimed::Tasks(claimed))
    }

    /// Claims the candidate `id` into `claimed` if no other transaction holds it and the
    /// lifecycle still finds it claimable; whether it did.
    async fn claim_one(
        &self,
        txn: &impl InTransaction,
        id: i64,
        lease_ttl: LeaseTtl,
        now: DateTime<Utc>,
        claimed: &mut Vec<StoredTask>,
    ) -> Result<bool> {
        let LockedOne::Found(row) = task::Entity::find_by_id(id)
            .one_for_update_skip_locked(txn)
            .await
            .map_err(database)?
        else {
            return Ok(false);
        };
        // A candidate is `decodable`; a row changed between the page and its lock may not be.
        let Ok(task) = StoredTask::decode(row.into_row()) else {
            return Ok(false);
        };
        let claim = TaskEvent::Claim { lease_ttl };
        let instance = self.instance.as_str();
        let applied = write_transition(txn, task, &claim, now, |row| {
            let started_at = row.started_at.unwrap_or(now);
            row.claimed_by = Some(instance.to_owned());
            row.processing_started_at = Some(now);
            row.last_heartbeat_at = Some(now);
            row.started_at = Some(started_at);
            // A reclaimed task's last worker left its progress text behind, as a release would
            // have cleared it.
            row.status_text = None;
            vec![
                (task::Column::ClaimedBy, Expr::value(instance)),
                (task::Column::ProcessingStartedAt, Expr::value(Some(now))),
                (task::Column::LastHeartbeatAt, Expr::value(Some(now))),
                (task::Column::StartedAt, Expr::value(Some(started_at))),
                (
                    task::Column::StatusText,
                    Expr::value(Option::<String>::None),
                ),
            ]
        })
        .await?;
        Ok(match applied {
            Applied::Written { task, .. } => {
                claimed.push(task);
                true
            }
            Applied::Refused { .. } | Applied::Purged | Applied::Missing => false,
        })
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
