//! Deleting ended sessions without waiting for live ones.

use std::num::NonZeroU32;

use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_db::lock::supports_row_locks;
use aster_forge_db::transaction::with_transaction;
use sea_orm::sea_query::{LockBehavior, LockType};
use sea_orm::{
    ColumnTrait as _, Condition, ConnectionTrait as _, DatabaseConnection, EntityTrait as _,
    QueryFilter as _, QueryOrder as _, QuerySelect as _,
};

use super::entity::{self as session, Column};
use crate::accounts::error::{AccountStoreError, Result};

/// Rows deleted per batch, each batch its own transaction.
const BATCH: u32 = 256;

/// Deletes up to `limit` ended sessions in id order, only those it can lock.
pub(super) async fn delete_expired(
    db: &DatabaseConnection,
    clock: &Clock,
    limit: NonZeroU32,
) -> Result<u64> {
    let now = clock
        .now_unlocked(WaitBound::RowLocksOf(
            "a session revoke or refresh that locked a session before it ended",
        ))
        .map_err(AccountStoreError::Clock)?;
    let locking = supports_row_locks(db.get_database_backend());
    let mut deleted = 0_u64;
    let mut left = u64::from(limit.get());
    while left > 0 {
        let batch = left.min(u64::from(BATCH));
        let removed = with_transaction(db, async |txn| -> Result<u64> {
            let ended = Condition::any()
                .add(Column::RevokedAt.is_not_null())
                .add(Column::RefreshExpiresAt.lte(now));
            let mut select = session::Entity::find()
                .select_only()
                .column(Column::Id)
                .filter(ended)
                .order_by_asc(Column::Id)
                .limit(batch);
            if locking {
                select = select.lock_with_behavior(LockType::Update, LockBehavior::SkipLocked);
            }
            let ids: Vec<String> = select.into_tuple().all(txn).await?;
            if ids.is_empty() {
                return Ok(0);
            }
            let removed = session::Entity::delete_many()
                .filter(Column::Id.is_in(ids))
                .exec(txn)
                .await?;
            Ok(removed.rows_affected)
        })
        .await?;
        deleted += removed;
        if removed < batch {
            break;
        }
        left -= removed;
    }
    aster_forge_logging::debug!(
        table = crate::SESSIONS_TABLE,
        deleted,
        limit = limit.get(),
        "ended sessions deleted"
    );
    Ok(deleted)
}
