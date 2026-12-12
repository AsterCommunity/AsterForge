//! The upkeep of the hold table (feature `accounts`): the expired holds in the order the removal of
//! unactivated registrations frees names in, their lock and delete, and the deletion of
//! placeholders.

use std::num::NonZeroU32;

use aster_forge_db::clock::Clock;
use aster_forge_db::lock::{KeyOrdered, LockedOne, LockingSelect as _};
use aster_forge_db::transaction::{InTransaction, with_transaction};
use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait as _, Condition, ConnectionTrait, DatabaseConnection, EntityTrait as _,
    QueryFilter as _, QueryOrder as _, QuerySelect as _,
};

use super::entity::{Column, Entity, Model};
use crate::accounts::error::{AccountStoreError, Result};

/// Rows deleted per batch, each batch its own transaction.
const BATCH: u32 = 256;

/// A hold that had expired when the removal of unactivated registrations read it, as it read it:
/// its name and expiry, the key of the removal's order.
#[derive(Clone, Debug)]
pub(crate) struct ExpiredHold {
    pub(crate) username: String,
    pub(crate) held_until: DateTime<Utc>,
}

/// Up to `limit` holds expired at `now` (placeholders aside), after `after`, in the order
/// `(held_until, username)`: the removal of unactivated registrations releases names in this
/// order. A plain read; each is locked and judged again in its own transaction.
pub(in crate::accounts) async fn expired(
    conn: &impl ConnectionTrait,
    now: DateTime<Utc>,
    after: Option<&ExpiredHold>,
    limit: u64,
) -> Result<Vec<ExpiredHold>> {
    let mut select = Entity::find()
        .filter(Column::HeldUntil.gt(DateTime::UNIX_EPOCH))
        .filter(Column::HeldUntil.lte(now));
    if let Some(after) = after {
        select = select.filter(
            Condition::any()
                .add(Column::HeldUntil.gt(after.held_until))
                .add(
                    Condition::all()
                        .add(Column::HeldUntil.eq(after.held_until))
                        .add(Column::Username.gt(after.username.as_str())),
                ),
        );
    }
    Ok(select
        .order_by_asc(Column::HeldUntil)
        .order_by_asc(Column::Username)
        .limit(limit)
        .all(conn)
        .await?
        .into_iter()
        .map(
            |Model {
                 username,
                 held_until,
             }| ExpiredHold {
                username,
                held_until,
            },
        )
        .collect())
}

/// Locks `hold`'s row unless another transaction holds it (`SKIP LOCKED`; a registration claiming
/// the name, say), then reads the clock after the lock: whether the row is still as read and
/// expired by that time. `false` leaves it for a later run.
pub(in crate::accounts) async fn lock_expired(
    txn: &impl InTransaction,
    clock: &Clock,
    hold: &ExpiredHold,
) -> Result<bool> {
    // A held row reads as absent, with no wait; on `SQLite` the writer lock already excludes
    // every other holder.
    let LockedOne::Found(locked) = Entity::find()
        .filter(Column::Username.eq(hold.username.as_str()))
        .one_for_update_skip_locked(txn)
        .await?
    else {
        return Ok(false);
    };
    let now = clock.now(&locked).map_err(AccountStoreError::Clock)?;
    let held_until = locked.into_row().held_until;
    Ok(held_until == hold.held_until && held_until <= now)
}

/// Deletes the hold on `username`, its full primary key, which this transaction locked
/// ([`lock_expired`]): #543's one-row exemption.
pub(in crate::accounts) async fn delete(txn: &impl InTransaction, username: &str) -> Result<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "#543 one-row exemption: one hold by its full primary key (the username), under the row lock `lock_expired` took in this transaction"
    )]
    let delete = Entity::delete_many();
    delete
        .filter(Column::Username.eq(username))
        .exec(txn)
        .await?;
    Ok(())
}

/// Deletes up to `limit` of the placeholders every `AccountStore::create_row` leaves (rows that
/// hold nothing), in batches of at most 256 rows, each its own transaction, and returns how many
/// it deleted.
///
/// A batch reads its candidates without a lock, then, in its transaction, locks those no one
/// holds in key order (one primary-key lookup each, `SKIP LOCKED`), and deletes by primary key
/// those still placeholders ([`KeyOrdered`], #543). So it waits for no registration, and a name held meanwhile keeps its
/// hold. On `MySQL` (repeatable read) the lookup of a candidate deleted since the read takes a gap
/// lock until the batch commits, which a claim of a name in that gap waits for: briefly, as the
/// batch locks nothing else. Deleting a placeholder frees no name, so nothing is judged by time.
pub(in crate::accounts) async fn delete_placeholders(
    db: &DatabaseConnection,
    limit: NonZeroU32,
) -> Result<u64> {
    let mut deleted = 0_u64;
    let mut left = limit.get();
    while left > 0 {
        let batch = left.min(BATCH);
        let candidates: Vec<String> = Entity::find()
            .select_only()
            .column(Column::Username)
            .filter(Column::HeldUntil.eq(DateTime::UNIX_EPOCH))
            .order_by_asc(Column::Username)
            .limit(u64::from(batch))
            .into_tuple()
            .all(db)
            .await?;
        aster_forge_db::pause_point!("username_holds.placeholders_selected");
        let last = u32::try_from(candidates.len()).is_ok_and(|found| found < batch);
        let removed = delete_batch(db, candidates).await?;
        deleted += removed;
        if last || removed == 0 {
            break;
        }
        left = left.saturating_sub(u32::try_from(removed).unwrap_or(left));
    }
    aster_forge_logging::debug!(
        table = "aster_forge_auth_username_holds",
        deleted,
        limit = limit.get(),
        "username placeholders deleted"
    );
    Ok(deleted)
}

/// Locks the candidates no one holds, in key order, and deletes those still placeholders, in one
/// transaction.
async fn delete_batch(db: &DatabaseConnection, candidates: Vec<String>) -> Result<u64> {
    if candidates.is_empty() {
        return Ok(0);
    }
    with_transaction(db, async |txn| -> Result<u64> {
        // Still a placeholder: a hold since the select moved `held_until` forward, never back to
        // the epoch.
        Ok(
            KeyOrdered::rows(Entity::find().filter(Column::Username.is_in(candidates)))
                .skip_locked()
                .recheck(Condition::all().add(Column::HeldUntil.eq(DateTime::UNIX_EPOCH)))
                .delete(txn)
                .await?,
        )
    })
    .await
}
