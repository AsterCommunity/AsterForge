//! Bounded deletion of expired rows, shared by the verification stores.

use std::num::NonZeroU32;

use sea_orm::{
    Condition, DatabaseConnection, DbErr, EntityTrait, QueryFilter as _, QuerySelect as _, Select,
    TryGetableMany,
};

/// Rows deleted per statement.
pub(super) const DELETE_BATCH: u32 = 256;

/// Deletes up to `limit` expired rows of `E`, in batches of at most [`DELETE_BATCH`] rows, each
/// statement committed on its own, and returns how many it deleted.
///
/// `expired` selects the expired rows, oldest first, as tuples `R` of the key columns and the
/// fence: a value that changes whenever the row is renewed (a token's issue id, a cooldown's
/// end); each batch reads at most [`DELETE_BATCH`] of them. `fenced(row)` is the condition
/// matching that row only while its fence is still the selected value. So a row
/// renewed between the select and the delete survives, even when the renewing instance's clock
/// lags this one's far enough that the renewed row also looks expired here.
pub(super) async fn delete_fenced<E: EntityTrait, R: TryGetableMany>(
    db: &DatabaseConnection,
    limit: NonZeroU32,
    expired: impl Fn() -> Select<E>,
    fenced: impl Fn(&R) -> Condition,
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
        let selected = rows
            .iter()
            .fold(Condition::any(), |selected, row| selected.add(fenced(row)));
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR2: an expired batch in one statement, an OR of each selected row's fence"
        )]
        let removed = E::delete_many()
            .filter(selected)
            .exec(db)
            .await?
            .rows_affected;
        deleted = deleted.saturating_add(removed);
        if found < batch {
            break;
        }
        remaining = remaining.saturating_sub(found);
    }
    Ok(deleted)
}
