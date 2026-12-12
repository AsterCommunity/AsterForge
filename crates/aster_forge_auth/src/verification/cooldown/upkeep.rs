//! The upkeep of the slot table: deleting slot rows that are free again, without waiting for a
//! take and without locking in another order than a take.

use std::num::NonZeroU32;

use aster_forge_db::clock::WaitBound;
use aster_forge_db::transaction::with_transaction;
use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait as _, DatabaseConnection, EntityTrait as _, QueryFilter as _, QueryOrder as _,
    QuerySelect as _,
};

use super::super::expiry::ExpiredRows;
use super::error::Result;
use super::{
    CooldownStore, CooldownStoreError, RowKey, WhenHeld, cooldown, database, delete_rows, key_of,
    lock_rows,
};

/// Rows deleted per batch, each batch its own transaction.
const BATCH: u32 = 256;

/// A candidate: its key, and the `available_at` it was selected with (the fence).
type Candidate = (String, String, i32, i16, DateTime<Utc>);

impl ExpiredRows for CooldownStore {
    type Error = CooldownStoreError;

    /// Deletes up to `limit` slot rows that are free again by now (taken slots whose period
    /// passed, and the free placeholders takes leave), oldest first, in batches of at most 256
    /// rows, each its own transaction, and returns how many it deleted. Run it periodically: the
    /// table then holds the slots still taken, plus the placeholders of takes since the last
    /// run (each take ensures subjects × the windows' counts rows).
    ///
    /// A batch reads its candidates without a lock, then, in its transaction, locks those no
    /// one holds in key order (one primary-key lookup each, `SKIP LOCKED`), and deletes by
    /// primary key those whose `available_at` is still the one it selected. So it waits for no
    /// take, never locks in another order than a take (a take that holds one of its rows is
    /// left alone, its row left for the next run), and a slot taken meanwhile survives even when
    /// the taking instance's clock lags this one's by more than the period.
    ///
    /// # Errors
    ///
    /// [`CooldownStoreError::Clock`] and [`CooldownStoreError::Database`]; batches deleted
    /// before an error stay deleted.
    async fn delete_expired(&self, limit: NonZeroU32) -> Result<u64> {
        let now = self
            .clock
            .now_unlocked(WaitBound::RowLocksOf(
                "a take that locked a slot before it was free",
            ))
            .map_err(CooldownStoreError::Clock)?;
        let mut deleted = 0_u64;
        let mut left = limit.get();
        while left > 0 {
            let batch = left.min(BATCH);
            let candidates: Vec<Candidate> = cooldown::Entity::find()
                .select_only()
                .column(cooldown::Column::SubjectDigest)
                .column(cooldown::Column::Purpose)
                .column(cooldown::Column::PeriodSecs)
                .column(cooldown::Column::Slot)
                .column(cooldown::Column::AvailableAt)
                .filter(cooldown::Column::AvailableAt.lte(now))
                .order_by_asc(cooldown::Column::AvailableAt)
                .limit(u64::from(batch))
                .into_tuple()
                .all(&self.db)
                .await
                .map_err(database)?;
            aster_forge_db::pause_point!("verification_cleanup.expired_selected");
            let last = u32::try_from(candidates.len()).is_ok_and(|found| found < batch);
            let removed = delete_batch(&self.db, candidates).await?;
            deleted = deleted.saturating_add(removed);
            if last || removed == 0 {
                break;
            }
            left = left.saturating_sub(u32::try_from(removed).unwrap_or(left));
        }
        aster_forge_logging::debug!(
            table = "aster_forge_auth_verification_cooldowns",
            deleted,
            limit = limit.get(),
            "expired verification rows deleted"
        );
        Ok(deleted)
    }
}

/// Locks the candidates no one holds and deletes those still as selected, in one transaction.
async fn delete_batch(db: &DatabaseConnection, candidates: Vec<Candidate>) -> Result<u64> {
    if candidates.is_empty() {
        return Ok(0);
    }
    with_transaction(db, async |txn| -> Result<u64> {
        let keys: Vec<RowKey> = candidates
            .iter()
            .map(|(digest, purpose, period, slot, _)| {
                (digest.clone(), purpose.clone(), *period, *slot)
            })
            .collect();
        let locked = lock_rows(txn, keys, WhenHeld::Skip).await?;
        // Still as selected: a take since the select moved `available_at` to its own
        // `now + period`, never back to the selected value, whatever the taking clock read.
        let unchanged: Vec<RowKey> = locked
            .iter()
            .filter(|row| {
                candidates
                    .iter()
                    .any(|(digest, purpose, period, slot, at)| {
                        *digest == row.subject_digest
                            && *purpose == row.purpose
                            && *period == row.period_secs
                            && *slot == row.slot
                            && *at == row.available_at
                    })
            })
            .map(key_of)
            .collect();
        delete_rows(txn, &unchanged).await
    })
    .await
}
