//! Bounded deletion of expired rows, shared by the verification stores.

use std::num::NonZeroU32;

use sea_orm::{
    Condition, DatabaseConnection, DbErr, EntityTrait, PrimaryKeyTrait, QueryFilter as _,
    QuerySelect as _, Select, TryGetableMany,
};

/// The primary-key value of `E`: one column's value, or a tuple of them.
type Key<E> = <<E as EntityTrait>::PrimaryKey as PrimaryKeyTrait>::ValueType;

/// Rows selected per batch.
pub(super) const DELETE_BATCH: u32 = 256;

/// Deletes up to `limit` expired rows of `E`, in batches of at most [`DELETE_BATCH`] rows, one
/// statement per row, each committed on its own, and returns how many it deleted.
///
/// `expired` selects the expired rows, oldest first, as tuples `R` of the key columns and the
/// fence: a value that changes whenever the row is renewed (a token's issue id, a cooldown's
/// end); each batch reads at most [`DELETE_BATCH`] of them. `fenced(row)` is that row's full
/// primary key and the condition that its fence is still the selected value. So a row renewed
/// between the select and the delete survives, even when the renewing instance's clock lags this
/// one's far enough that the renewed row also looks expired here. Rows deleted before an error,
/// in its batch too, stay deleted.
pub(super) async fn delete_fenced<E: EntityTrait, R: TryGetableMany>(
    db: &DatabaseConnection,
    limit: NonZeroU32,
    expired: impl Fn() -> Select<E>,
    fenced: impl Fn(R) -> (Key<E>, Condition),
) -> Result<u64, DbErr> {
    let mut remaining = limit.get();
    let mut deleted = 0_u64;
    while remaining > 0 {
        let batch = remaining.min(DELETE_BATCH);
        let rows: Vec<R> = expired()
            .limit(u64::from(batch))
            .into_tuple()
            .all(db)
            .await?;
        if rows.is_empty() {
            break;
        }
        aster_forge_db::pause_point!("verification_cleanup.expired_selected");
        let found = u32::try_from(rows.len()).unwrap_or(batch);
        for row in rows {
            let (key, fence) = fenced(row);
            deleted = deleted.saturating_add(delete_one::<E>(db, key, fence).await?);
        }
        if found < batch {
            break;
        }
        remaining = remaining.saturating_sub(found);
    }
    Ok(deleted)
}

/// Deletes the row of `E` with the full primary key `key` while it matches `fence`, and returns
/// how many rows it deleted (0 or 1): #543's one-row exemption, one statement by the full key
/// (`delete_by_id`, so never a range), run on its own on the pool, never in a caller's
/// transaction, so it locks that row and nothing else, and there is no lock order to keep.
async fn delete_one<E: EntityTrait>(
    db: &DatabaseConnection,
    key: Key<E>,
    fence: Condition,
) -> Result<u64, DbErr> {
    Ok(E::delete_by_id(key)
        .filter(fence)
        .exec(db)
        .await?
        .rows_affected)
}
