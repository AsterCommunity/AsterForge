//! Deleting ended sessions without waiting for anyone, and without locking live ones.

use std::collections::BTreeSet;
use std::num::NonZeroU32;

use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_db::transaction::with_transaction;
use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait as _, Condition, DatabaseConnection, EntityTrait as _, QueryFilter as _,
    QueryOrder as _, QuerySelect as _,
};

use super::entity::{self as session, Column};
use crate::accounts::error::{AccountStoreError, Result};

/// Rows deleted per batch, each batch its own transaction.
const BATCH: u32 = 256;

/// Ended at `now`: revoked, or past its refresh expiry. Neither comes back: a revoked row stays
/// revoked, and an expired one can no longer be refreshed.
fn ended(now: DateTime<Utc>) -> Condition {
    Condition::any()
        .add(Column::RevokedAt.is_not_null())
        .add(Column::RefreshExpiresAt.lte(now))
}

/// Deletes up to `limit` ended sessions in id order, in batches.
///
/// A batch reads its candidates without a lock, then, in its transaction, locks their accounts
/// that no one else holds (`SKIP LOCKED`, one primary-key lookup each) and deletes those
/// accounts' candidates still there by primary key, the ended condition checked again. So it takes the account before the row like every other
/// path, waits for no one, and locks no live row and no range: a sign-in or a refresh of another
/// account never waits for it. An account someone holds is left for the next run.
pub(super) async fn delete_expired(
    db: &DatabaseConnection,
    clock: &Clock,
    limit: NonZeroU32,
) -> Result<u64> {
    let now = clock
        .now_unlocked(WaitBound::NoLock)
        .map_err(AccountStoreError::Clock)?;
    let mut deleted = 0_u64;
    let mut left = u64::from(limit.get());
    while left > 0 {
        let batch = left.min(u64::from(BATCH));
        let candidates: Vec<(String, i64)> = session::Entity::find()
            .select_only()
            .column(Column::Id)
            .column(Column::AccountId)
            .filter(ended(now))
            .order_by_asc(Column::Id)
            .limit(batch)
            .into_tuple()
            .all(db)
            .await?;
        aster_forge_db::pause_point!("sessions_cleanup.selected");
        let last = usize::try_from(batch).is_ok_and(|batch| candidates.len() < batch);
        let removed = delete_batch(db, now, candidates).await?;
        deleted += removed;
        if last || removed == 0 {
            break;
        }
        left = left.saturating_sub(removed);
    }
    aster_forge_logging::debug!(
        table = crate::SESSIONS_TABLE,
        deleted,
        limit = limit.get(),
        "ended sessions deleted"
    );
    Ok(deleted)
}

/// Locks the candidates' accounts no one holds and deletes their candidates, in one transaction.
async fn delete_batch(
    db: &DatabaseConnection,
    now: DateTime<Utc>,
    candidates: Vec<(String, i64)>,
) -> Result<u64> {
    if candidates.is_empty() {
        return Ok(0);
    }
    with_transaction(db, async |txn| -> Result<u64> {
        let accounts: BTreeSet<i64> = candidates.iter().map(|(_, account)| *account).collect();
        let held: BTreeSet<i64> = crate::accounts::rows::lock_unheld(txn, accounts)
            .await?
            .into_iter()
            .collect();
        let ids: Vec<&str> = candidates
            .iter()
            .filter(|(_, account)| held.contains(account))
            .map(|(id, _)| id.as_str())
            .collect();
        if ids.is_empty() {
            return Ok(0);
        }
        // Only the candidates still there: another cleanup may have deleted some since they were
        // read, and a delete of a missing key takes a gap lock on `MySQL`. Nothing else deletes
        // them while their accounts are held.
        let present: Vec<String> = session::Entity::find()
            .select_only()
            .column(Column::Id)
            .filter(Column::Id.is_in(ids))
            .into_tuple()
            .all(txn)
            .await?;
        if present.is_empty() {
            return Ok(0);
        }
        let removed = session::Entity::delete_many()
            .filter(Column::Id.is_in(present))
            .filter(ended(now))
            .exec(txn)
            .await?;
        aster_forge_db::pause_point!("sessions_cleanup.deleted");
        Ok(removed.rows_affected)
    })
    .await
}
