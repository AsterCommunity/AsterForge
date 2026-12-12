//! Retention cleanups (#706): the cutoff of a retention, and the deletion in batches of the rows
//! older than it. Every domain's upkeep that deletes by age uses both, so the epoch guard and the
//! batching are written once.

use std::num::NonZeroU32;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sea_orm::{
    Condition, DatabaseConnection, EntityTrait, PrimaryKeyTrait, QueryFilter, QueryOrder,
    QuerySelect,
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
/// columns the rows are ordered by, ascending), and returns how many it deleted. Any primary key
/// works: the rows go by their keys, read by [`KeyOrdered`].
///
/// The rows go in batches of at most [`DELETE_BATCH`], one transaction each: [`KeyOrdered`] (#543)
/// reads the keys of the batch's oldest matching rows, then deletes them one key at a time in key
/// order, skipping a row another transaction holds (`SKIP LOCKED`, left for the next call) and
/// deleting only a row that still matches `expired` under its lock. The call ends at a batch that
/// deleted nothing (none left, or every row of it held: they wait for the next call) or when the
/// budget is spent. A batch with a held row goes on to the next, which selects the oldest rows
/// again, held ones included: progress goes on as long as each batch frees at least one row, so
/// one held row doesn't stop the rest, and a batch of only held rows (the head of the selection
/// held) ends the call at once rather than selecting that head again. The cost is one last batch
/// that finds nothing. So it never waits for another transaction on `PostgreSQL` or
/// `MySQL` and never locks a range; on `SQLite` each batch begins with `BEGIN IMMEDIATE` and
/// waits for the writer lock like any other write.
///
/// # Errors
///
/// [`DbError`] when a statement fails; batches committed before it stay deleted.
pub async fn delete_in_batches<E>(
    db: &DatabaseConnection,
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
        let removed = with_transaction(db, async |txn| -> Result<u64, DbError> {
            let mut matching = E::find().filter(expired()).limit(u64::from(batch));
            for column in oldest_first {
                matching = matching.order_by_asc(*column);
            }
            let removed = KeyOrdered::rows(matching)
                .skip_locked()
                .recheck(expired())
                .delete(txn)
                .await?;
            crate::pause_point!("retention.batch.deleted");
            Ok(removed)
        })
        .await?;
        deleted = deleted.saturating_add(removed);
        if removed == 0 {
            break;
        }
        left = left.saturating_sub(u32::try_from(removed).unwrap_or(batch));
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests;
