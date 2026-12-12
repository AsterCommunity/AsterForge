//! Rows set aside by a flag of their own (`quarantined_at`, with its reason in
//! `quarantined_for`): rows the store cannot read ([`Quarantine::Unreadable`], below), and tasks
//! whose finish failed on every attempt ([`Quarantine::Finish`], set by the executor on the
//! lifecycle's [`TaskQuarantine::SetAside`](crate::TaskQuarantine::SetAside); claims skip them,
//! purges never delete them, the recheck leaves them, and they stay listed).
//!
//! A claim or a purge that locks a candidate row and cannot decode it (a value the lifecycle does
//! not know, or one the driver cannot read into its column's type) marks it quarantined by id, in
//! its own transaction (the `UPDATE` reads no other column, so nothing else needs to decode).
//! Claims and purges skip a quarantined row, so a bad row costs one lock and one write, never a
//! slot or a pass-over in every poll. The rule: a row is quarantined when a claim or purge meets
//! it unflagged and cannot decode it, and stays quarantined until a reconcile's recheck decodes it;
//! a row broken again after that is quarantined again. Each reconcile (`TaskStore::reconcile`, a
//! step of the upkeep on every pass) rechecks a batch of its namespace's quarantined rows and
//! clears the mark of any that decodes now, so a row an operator repaired in place is claimed
//! again after the next reconcile (or a few, for more quarantined rows than a batch), with no
//! restart. The executor (`apply`, `apply_in`) and the fence (`fence_in`)
//! only refuse such a row (`CorruptRow`); the next claim or purge that meets it quarantines it.
//!
//! The limit: a bad row no claim or purge ever meets (a finished row without a finish time, a
//! status no Forge version writes, a due time in the far future) is never quarantined or counted;
//! it shows only in a listing's `undecodable`.
use aster_forge_db::is_row_decode_failure;
use aster_forge_db::lock::{LockedOne, LockingSelect as _};
use aster_forge_db::transaction::InTransaction;
use aster_forge_utils::reverse_dns::ReverseDns;
use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Expr, SimpleExpr};
use sea_orm::{
    ColumnTrait as _, Condition, EntityTrait as _, QueryFilter as _, QueryOrder as _,
    QuerySelect as _,
};

use super::entity::task::{Column, Entity};
use super::row::StoredTask;
use super::{Result, database};

/// Why a row is set aside, as `quarantined_for` stores it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Quarantine {
    /// The row does not decode: a reconcile's recheck clears the mark once it does.
    Unreadable,
    /// Finishing the task (its outcome with the kind's `on_finished_in`) failed on every
    /// attempt: it decodes, and only an operator clears the mark.
    Finish,
}

impl Quarantine {
    /// The stored value.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Unreadable => "unreadable",
            Self::Finish => "finish",
        }
    }

    /// The columns that lift a row's mark.
    pub(crate) fn lifted() -> [(Column, SimpleExpr); 2] {
        [
            (
                Column::QuarantinedAt,
                Expr::value(Option::<DateTime<Utc>>::None),
            ),
            (Column::QuarantinedFor, Expr::value(Option::<&str>::None)),
        ]
    }

    /// The columns that set a row aside at `now` for this reason.
    pub(crate) fn columns(self, now: DateTime<Utc>) -> [(Column, SimpleExpr); 2] {
        [
            (Column::QuarantinedAt, Expr::value(Some(now))),
            (Column::QuarantinedFor, Expr::value(Some(self.as_str()))),
        ]
    }
}

/// Quarantined rows one reconcile rechecks, at most.
pub(super) const RECHECK_BATCH: u64 = 256;

/// Marks the task `id` quarantined at `now`, by id alone, in `txn` (which holds its row lock).
///
/// # Errors
///
/// [`super::TaskStoreError::Database`] when the statement fails.
pub(super) async fn quarantine(
    txn: &impl InTransaction,
    id: i64,
    now: DateTime<Utc>,
) -> Result<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "one task row by its primary key, which the caller's read locked"
    )]
    let mut update = Entity::update_many();
    for (column, value) in Quarantine::Unreadable.columns(now) {
        update = update.col_expr(column, value);
    }
    update
        .filter(Column::Id.eq(id))
        .exec(txn)
        .await
        .map_err(database)?;
    Ok(())
}

/// Rechecks up to [`RECHECK_BATCH`] quarantined tasks of `namespace` with ids above `after`, in
/// id order, each under its row lock (`SKIP LOCKED`), and clears the mark of each that decodes
/// now. Returns how many it cleared and where the next batch starts: after the last id read when
/// the batch was full, from the first id again when it reached the end (so with fewer than a
/// batch of quarantined rows, every reconcile rechecks them all).
///
/// # Errors
///
/// [`super::TaskStoreError::Database`] when a statement fails (never for a row that still does
/// not decode).
pub(super) async fn recheck(
    txn: &impl InTransaction,
    namespace: &ReverseDns,
    after: i64,
) -> Result<(u64, i64)> {
    let ids: Vec<i64> = Entity::find()
        .select_only()
        .column(Column::Id)
        .filter(Column::Namespace.eq(namespace.as_str()))
        .filter(Column::QuarantinedAt.is_not_null())
        // A row set aside for its finish decodes: only an operator readmits it.
        .filter(
            Condition::any()
                .add(Column::QuarantinedFor.is_null())
                .add(Column::QuarantinedFor.ne(Quarantine::Finish.as_str())),
        )
        .filter(Column::Id.gt(after))
        .order_by_asc(Column::Id)
        .limit(RECHECK_BATCH)
        .into_tuple()
        .all(txn)
        .await
        .map_err(database)?;
    let mut cleared: u64 = 0;
    for id in &ids {
        let decodes = match Entity::find_by_id(*id)
            .one_for_update_skip_locked(txn)
            .await
        {
            Ok(LockedOne::Found(row)) => StoredTask::decode(row.into_row()).is_ok(),
            Ok(LockedOne::Absent) => false,
            Err(error) if is_row_decode_failure(&error) => false,
            Err(error) => return Err(database(error)),
        };
        if decodes {
            #[expect(
                clippy::disallowed_methods,
                reason = "one task row by its primary key, which the recheck's read locked"
            )]
            let update = Entity::update_many();
            let mut update = update;
            for (column, value) in Quarantine::lifted() {
                update = update.col_expr(column, value);
            }
            update
                .filter(Column::Id.eq(*id))
                .exec(txn)
                .await
                .map_err(database)?;
            cleared = cleared.saturating_add(1);
        }
    }
    let full = u64::try_from(ids.len()).is_ok_and(|read| read == RECHECK_BATCH);
    let next = ids.last().copied().filter(|_| full).unwrap_or(0);
    Ok((cleared, next))
}
