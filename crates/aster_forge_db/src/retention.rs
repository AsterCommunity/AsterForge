//! Retention cleanups (#706): the cutoff of a retention, and the deletion in batches of the rows
//! older than it. Every domain's upkeep that deletes by age uses both, so the epoch guard and the
//! batching are written once.

use std::num::NonZeroU32;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, Condition, DatabaseConnection, EntityTrait, PrimaryKeyTrait, QueryFilter,
    QueryOrder, QuerySelect,
};

use crate::DbError;
use crate::lock::KeyOrdered;
use crate::transaction::with_transaction;

/// How many rows one transaction of [`delete_in_batches`] deletes at most: one batch of keys is in
/// memory at a time, and no transaction holds its locks for long.
pub const DELETE_BATCH: u32 = 256;

/// `now - retention`, the time before which a row is past `retention`; `None` when nothing can be
/// older: the subtraction overflows (`Duration::MAX`, say) or the cutoff is at or before the Unix
/// epoch. Every stored time is after the epoch, and a cutoff far before it is a value `PostgreSQL`
/// and `MySQL` cannot bind, so a caller that gets `None` sends no query.
#[must_use]
pub fn cutoff(now: DateTime<Utc>, retention: Duration) -> Option<DateTime<Utc>> {
    chrono::Duration::from_std(retention)
        .ok()
        .and_then(|retention| now.checked_sub_signed(retention))
        .filter(|cutoff| *cutoff > DateTime::UNIX_EPOCH)
}

/// Deletes up to `limit` rows of `E` that match `expired`, oldest first (`oldest_first`, the
/// columns the rows are ordered by, ascending), and returns how many it deleted.
///
/// The rows go in batches of at most [`DELETE_BATCH`], one transaction each: a batch reads the
/// keys (`id`) of its oldest matching rows, then deletes them through [`KeyOrdered`] (#543), one
/// key at a time in key order, skipping a row another transaction holds (`SKIP LOCKED`, left for
/// the next call) and deleting only a row that still matches `expired` under its lock. The call
/// ends when a batch reads fewer rows than it asked for (none left), when a batch deletes nothing
/// (another cleanup holds it whole: reading it again would only spend the budget), or when the
/// budget is spent. So it never waits for another transaction on `PostgreSQL` or `MySQL` and
/// never locks a range; on `SQLite` each batch begins with `BEGIN IMMEDIATE` and waits for the
/// writer lock like any other write.
///
/// # Errors
///
/// [`DbError`] when a statement fails; batches committed before it stay deleted.
pub async fn delete_in_batches<E>(
    db: &DatabaseConnection,
    id: E::Column,
    oldest_first: &[E::Column],
    expired: impl Fn() -> Condition + Send + Sync,
    limit: NonZeroU32,
) -> Result<u64, DbError>
where
    E: EntityTrait,
    <E::PrimaryKey as PrimaryKeyTrait>::ValueType: Ord,
{
    let mut deleted = 0_u64;
    let mut left = limit.get();
    while left > 0 {
        let batch = left.min(DELETE_BATCH);
        let (read, removed) = with_transaction(db, async |txn| -> Result<(u32, u64), DbError> {
            let mut select = E::find()
                .select_only()
                .column(id)
                .filter(expired())
                .limit(u64::from(batch));
            for column in oldest_first {
                select = select.order_by_asc(*column);
            }
            let ids: Vec<i64> = select.into_tuple().all(txn).await?;
            if ids.is_empty() {
                return Ok((0, 0));
            }
            let read = u32::try_from(ids.len()).unwrap_or(batch);
            let removed = KeyOrdered::rows(E::find().filter(id.is_in(ids)))
                .skip_locked()
                .recheck(expired())
                .delete(txn)
                .await?;
            Ok((read, removed))
        })
        .await?;
        deleted = deleted.saturating_add(removed);
        if read < batch || removed == 0 {
            break;
        }
        left = left.saturating_sub(read);
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests;
