//! A consumer's claim of a lane's due tasks, under the lane's lock and within its quotas.

use std::num::NonZeroU32;

use aster_forge_db::clock::{TxnClock, WaitBound};
use aster_forge_db::lock::{LockedOne, LockingSelect as _, ensure_locked};
use aster_forge_db::retry::RetryConfig;
use aster_forge_db::transaction::{
    Attempt, InTransaction, with_transaction, with_transaction_retrying,
};
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::reverse_dns::ReverseDns;
use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait as _, Condition, DatabaseBackend, EntityTrait as _, PaginatorTrait as _,
    QueryFilter as _, QuerySelect as _,
};

use super::apply::{Applied, write_transition};
use super::entity::{lane, task};
use super::row::{StoredTask, latest_lease, status_str};
use super::walk::Candidates;
use super::{Result, TaskStore, TaskStoreError, database};
use crate::{LeaseTtl, TaskEvent, TaskPhase, TaskStatus};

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

/// A task a claim took, as written, and what it was before.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Claimed {
    /// The task as the claim wrote it.
    pub(crate) task: StoredTask,
    /// Whether another worker held it before.
    pub(crate) origin: ClaimOrigin,
}

/// What a claimed task was before its claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaimOrigin {
    /// Queued (or a cancellation requested while queued): nobody held it.
    Queued,
    /// A worker held it and its lease ended: this claim takes it over.
    TakenOver,
}

/// What one claim transaction found.
pub(super) enum LaneClaimed {
    /// The tasks it claimed, and the ids of the rows it quarantined.
    Tasks(Vec<Claimed>, Vec<i64>),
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
    /// claim runs again. That keeps the lane claim's first statement one locking read that writes
    /// nothing, the whole of an idle poll: ensuring the row inside the claim (`ensure_locked`)
    /// would add its upsert to every poll, which updates the row it finds (`PostgreSQL` writes a
    /// new row version each time). On `SQLite`, where that transaction would take the writer
    /// lock, a read outside it comes first and an idle poll is that read alone (#809).
    ///
    /// The candidates are walked in `(next_run_at, id)` order ([`Candidates`]): a task another
    /// transaction holds (a heartbeat, a product's cancellation or fence) or one the lifecycle
    /// refuses is passed over without taking a slot, at most 256 per claim, and the claim goes
    /// on. A row that does not decode (written outside the store) is quarantined in the claim's
    /// transaction; claims skip it until a purge finds it decodable again and clears the mark.
    /// The quota counts live leases of rows that are not quarantined and end at most a day (the
    /// longest lease) from now. A lease further out was written outside the store, so its task is
    /// a candidate instead: decoding refuses a lease more than a day after the row's `updated_at`,
    /// which such a lease always is unless `updated_at` is itself in the future, so the walk
    /// quarantines it (otherwise the lifecycle refuses the claim as `Leased` and the walk passes
    /// it over).
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Clock`] and [`TaskStoreError::Database`]; nothing is claimed then.
    pub(crate) async fn claim(&self, request: &LaneClaim<'_>) -> Result<Vec<Claimed>> {
        if request.local == 0
            || request.kinds.is_empty()
            || !self
                .any_due(|now| Condition::all().add(of_lane(request)).add(claimable(now)))
                .await?
        {
            return Ok(Vec::new());
        }
        let claimed = match self.claim_in_lane(request).await? {
            LaneClaimed::LaneMissing => {
                self.ensure_lane(request.namespace, request.lane).await?;
                // A lane deleted again in between claims nothing this time.
                self.claim_in_lane(request).await?
            }
            claimed @ LaneClaimed::Tasks(..) => claimed,
        };
        Ok(match claimed {
            LaneClaimed::Tasks(tasks, quarantined) => {
                self.announce_quarantined(request.namespace, &quarantined);
                tasks
            }
            LaneClaimed::LaneMissing => Vec::new(),
        })
    }

    /// Creates the row of `lane` unless it exists, in a short transaction of its own, for a claim
    /// that found none.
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

    /// Claims up to `limit` tasks of `kinds` whose cancellation waits to be finished (a requested
    /// cancellation nobody holds: queued when it was requested, or its worker's lease ended),
    /// outside every lane quota: finishing one runs only the kind's `on_finished_in`, never its
    /// handler, so a paused or full lane does not keep it `Canceling`. Each goes through the
    /// lifecycle's `Claim` (token + 1, a lease of `lease_ttl`), oldest first, with `SKIP LOCKED`.
    ///
    /// The clock is read in the transaction before its first statement: no lock precedes it (no
    /// lane row is locked), and every row lock after it is taken with `SKIP LOCKED`. Unlike the
    /// lane claim ([`Self::claim_in`]), its first statement is the candidate page read. On `SQLite`
    /// a read outside the transaction comes first, and an idle poll is that read alone (#809).
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Clock`] and [`TaskStoreError::Database`]; nothing is claimed then.
    pub(crate) async fn claim_cancellations(
        &self,
        namespace: &ReverseDns,
        kinds: &[&str],
        limit: u32,
        lease_ttl: LeaseTtl,
    ) -> Result<Vec<Claimed>> {
        if limit == 0
            || kinds.is_empty()
            || !self
                .any_due(|now| unfinished_cancellations(namespace, kinds, now))
                .await?
        {
            return Ok(Vec::new());
        }
        let wanted = usize::try_from(limit).unwrap_or(usize::MAX);
        let (claimed, quarantined) = with_transaction_retrying(
            &self.db,
            &RetryConfig::deadlock(),
            |Attempt { txn, .. }| {
                Box::pin(async move {
                    let now = self
                        .clock
                        .now_unlocked(WaitBound::RowLocksOf(
                            "another task write transaction, at BEGIN on SQLite",
                        ))
                        .map_err(TaskStoreError::Clock)?;
                    let mut candidates = Candidates::new(
                        unfinished_cancellations(namespace, kinds, now),
                        task::Column::NextRunAt,
                        now,
                    );
                    let claimed = Self::claim_candidates(
                        txn,
                        &self.instance,
                        &mut candidates,
                        wanted,
                        lease_ttl,
                        now,
                    )
                    .await?;
                    Ok::<_, TaskStoreError>((claimed, candidates.into_quarantined()))
                })
            },
            TaskStoreError::is_retryable,
        )
        .await?;
        self.announce_quarantined(namespace, &quarantined);
        Ok(claimed)
    }

    /// Whether a claim may find a task of `selection` (not quarantined) at the clock's reading:
    /// on `SQLite` one read outside any transaction, elsewhere `true` without a read (#809). A
    /// write transaction on `SQLite` begins `IMMEDIATE`, taking the database's writer lock before
    /// its first statement, so an idle poll would hold back every other writer for nothing; on
    /// `PostgreSQL` and `MySQL` the lane claim's first statement locks one row (the cancellation
    /// claim locks no lane row). The probe decides
    /// nothing: a task it misses waits for the next poll, and one it finds that is gone by the
    /// claim's transaction is claimed by nobody.
    async fn any_due(&self, selection: impl FnOnce(DateTime<Utc>) -> Condition) -> Result<bool> {
        if self.db.get_database_backend() != DatabaseBackend::Sqlite {
            return Ok(true);
        }
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(TaskStoreError::Clock)?;
        let due: Option<i64> = task::Entity::find()
            .select_only()
            .column(task::Column::Id)
            .filter(selection(now))
            .filter(task::Column::QuarantinedAt.is_null())
            .into_tuple()
            .one(&self.db)
            .await
            .map_err(database)?;
        Ok(due.is_some())
    }

    /// One claim transaction, run again after a deadlock or a serialization failure.
    async fn claim_in_lane(&self, request: &LaneClaim<'_>) -> Result<LaneClaimed> {
        with_transaction_retrying(
            &self.db,
            &RetryConfig::deadlock(),
            |Attempt { txn, .. }| {
                Box::pin(Self::claim_in(txn, &self.clock, &self.instance, request))
            },
            TaskStoreError::is_retryable,
        )
        .await
    }

    /// The claim under the lane's lock, with the store's clock as a [`TxnClock`]: it reads only
    /// after that lock, with its witness (#852).
    pub(super) async fn claim_in(
        txn: &impl InTransaction,
        clock: &TxnClock,
        instance: &RuntimeId,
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
        let now = clock.now(&lane).map_err(TaskStoreError::Clock)?;
        aster_forge_db::pause_point!("tasks_claim.lane_locked");
        let held = task::Entity::find()
            .filter(of_lane(request))
            .filter(task::Column::Status.is_in(held_statuses()))
            .filter(task::Column::LeaseExpiresAt.gt(now))
            .filter(task::Column::LeaseExpiresAt.lte(latest_lease(now)))
            .filter(task::Column::QuarantinedAt.is_null())
            .count(txn)
            .await
            .map_err(database)?;
        let available = usize::try_from(available(request, held)).unwrap_or(usize::MAX);
        let mut candidates = Candidates::new(
            Condition::all().add(of_lane(request)).add(claimable(now)),
            task::Column::NextRunAt,
            now,
        );
        let claimed = Self::claim_candidates(
            txn,
            instance,
            &mut candidates,
            available,
            request.lease_ttl,
            now,
        )
        .await?;
        Ok(LaneClaimed::Tasks(claimed, candidates.into_quarantined()))
    }

    /// Claims up to `wanted` of the walk's candidates, each locked: one the lifecycle no longer
    /// finds claimable is passed over.
    async fn claim_candidates(
        txn: &impl InTransaction,
        instance: &RuntimeId,
        candidates: &mut Candidates,
        wanted: usize,
        lease_ttl: LeaseTtl,
        now: DateTime<Utc>,
    ) -> Result<Vec<Claimed>> {
        let mut claimed = Vec::new();
        while claimed.len() < wanted {
            let Some(task) = candidates
                .next(txn, wanted.saturating_sub(claimed.len()))
                .await?
            else {
                break;
            };
            match Self::claim_one(txn, instance, task, lease_ttl, now).await? {
                Some(task) => claimed.push(task),
                None => candidates.pass_over(),
            }
        }
        Ok(claimed)
    }

    /// Claims the locked candidate `task` if the lifecycle still finds it claimable.
    async fn claim_one(
        txn: &impl InTransaction,
        instance: &RuntimeId,
        task: StoredTask,
        lease_ttl: LeaseTtl,
        now: DateTime<Utc>,
    ) -> Result<Option<Claimed>> {
        let claim = TaskEvent::Claim { lease_ttl };
        let origin = match task.state.phase {
            TaskPhase::Processing { .. } => ClaimOrigin::TakenOver,
            TaskPhase::Canceling { .. } if task.row.processing_started_at.is_some() => {
                ClaimOrigin::TakenOver
            }
            TaskPhase::Pending { .. }
            | TaskPhase::Retry { .. }
            | TaskPhase::Canceling { .. }
            | TaskPhase::Succeeded { .. }
            | TaskPhase::Failed { .. }
            | TaskPhase::Canceled { .. } => ClaimOrigin::Queued,
        };
        let instance = instance.as_str();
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
            Applied::Written { task, .. } => Some(Claimed { task, origin }),
            Applied::Refused { .. } | Applied::Purged | Applied::Missing => None,
        })
    }
}

/// The lane's tasks: its namespace and kinds.
fn of_lane(request: &LaneClaim<'_>) -> Condition {
    Condition::all()
        .add(task::Column::Namespace.eq(request.namespace.as_str()))
        .add(task::Column::Kind.is_in(request.kinds.iter().copied()))
}

/// The requested cancellations of `kinds` that nobody holds at `now`: queued when requested, or
/// their worker's lease ended.
fn unfinished_cancellations(
    namespace: &ReverseDns,
    kinds: &[&str],
    now: DateTime<Utc>,
) -> Condition {
    Condition::all()
        .add(task::Column::Namespace.eq(namespace.as_str()))
        .add(task::Column::Kind.is_in(kinds.iter().copied()))
        .add(task::Column::Status.eq(status_str(TaskStatus::Canceling)))
        .add(
            Condition::any()
                .add(task::Column::LeaseExpiresAt.lte(now))
                .add(task::Column::LeaseExpiresAt.is_null())
                .add(task::Column::LeaseExpiresAt.gt(latest_lease(now))),
        )
}

/// The statuses whose task a worker holds: with a live lease, they count against the quota.
fn held_statuses() -> [&'static str; 2] {
    [
        status_str(TaskStatus::Processing),
        status_str(TaskStatus::Canceling),
    ]
}

/// The tasks a claim at `now` may take, as [`TaskState::next`](crate::TaskState::next) decides a
/// `Claim`: queued and due, or held under a lease that ended (an imported held task without a
/// lease counts as ended). A held task whose lease ends more than a day (the longest lease) from
/// now is a candidate too, so it holds no cluster slot: decoding refuses a lease more than a day
/// after `updated_at`, so the walk quarantines it unless `updated_at` is itself in the future.
fn claimable(now: DateTime<Utc>) -> Condition {
    Condition::any()
        .add(
            Condition::all()
                .add(task::Column::Status.is_in([
                    status_str(TaskStatus::Pending),
                    status_str(TaskStatus::Retry),
                ]))
                .add(task::Column::NextRunAt.lte(now)),
        )
        .add(
            Condition::all()
                // A `Canceling` task whose lease ended is the cancellation consumer's
                // (`claim_cancellations`): a lane never spends its quota finishing one.
                .add(task::Column::Status.eq(status_str(TaskStatus::Processing)))
                .add(
                    Condition::any()
                        .add(task::Column::LeaseExpiresAt.lte(now))
                        .add(task::Column::LeaseExpiresAt.is_null())
                        .add(task::Column::LeaseExpiresAt.gt(latest_lease(now))),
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
