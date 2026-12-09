//! Every statement on `aster_forge_auth_username_holds`: the claim every
//! [`AccountStore::create`] makes of its username first, the hold a registration with a taken
//! address leaves on it, and their upkeep. A hold names no account and holds no address.
//!
//! Why a claim first: a registration with a taken address must answer like one with a free
//! address, and the free one leaves an account with the name. So the taken one holds the name
//! ([`AccountStore::hold_in`]) for the store's registration window, and registering the name
//! again answers "username taken" in both cases until the upkeep deletes the expired hold. A
//! concurrent registration of the name must wait for the one that holds it, as it waits for an
//! account insert of the name. On `PostgreSQL` only a conflicting insert
//! waits for a row another transaction is inserting, so every `create` claims the name with an
//! insert into this table before it inserts the account: the claim is the one name-taken check
//! over accounts and holds.

use std::num::NonZeroU32;

use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_db::lock;
use aster_forge_db::schema::TableSpec;
use aster_forge_db::transaction::{InTransaction, with_transaction};
use chrono::{DateTime, Utc};
use sea_orm::sea_query::{LockBehavior, LockType};
use sea_orm::{
    ColumnTrait as _, ConnectionTrait as _, DatabaseConnection, EntityTrait as _, QueryFilter as _,
    QueryOrder as _, QuerySelect as _, Set,
};

use super::error::{AccountStoreError, Result};
use super::store::AccountStore;

mod entity;

use entity::{ActiveModel, Column, Entity, Model};

/// Rows deleted per batch, each batch its own transaction.
const BATCH: u32 = 256;

/// The hold table, for the accounts domain's verified set.
pub(super) fn tables() -> Vec<TableSpec> {
    vec![TableSpec::of::<Entity>()]
}

/// The hold table as the migrated schema has it, for the accounts domain's schema test.
#[cfg(all(test, feature = "migrations"))]
pub(super) fn entity_table() -> aster_forge_db_migration::testing::EntityTable {
    use super::migrations::names;
    aster_forge_db_migration::testing::EntityTable::of::<Entity>()
        .index(names::HELD_UNTIL_INDEX, &[names::HELD_UNTIL])
        .binary_key(names::HOLD_USERNAME)
}

/// What a claim found.
pub(super) enum Claim {
    /// No live hold: the name's row is this transaction's, locked, and the clock was read after
    /// its lock.
    Free(DateTime<Utc>),
    /// A hold has the name: until the upkeep deletes it, even past its expiry.
    Held,
}

/// Claims `username`: ensures its row (an epoch placeholder when there is none) and locks it,
/// waiting for a transaction that claims it too, then reads the clock (the claim's time) and
/// tells whether a hold has it. The placeholder holds nothing; upkeep deletes it. A hold counts
/// until the upkeep deletes it, not until its expiry: an account that never activated keeps the
/// name until `AccountFlows::delete_unactivated` removes it, and that run deletes the expired
/// holds too, so neither frees the name before the other.
pub(super) async fn claim(
    txn: &impl InTransaction,
    clock: &Clock,
    username: &str,
) -> Result<Claim> {
    let placeholder = ActiveModel {
        username: Set(username.to_owned()),
        held_until: Set(DateTime::UNIX_EPOCH),
    };
    let locked = lock::ensure_locked(txn, placeholder, [Column::Username]).await?;
    aster_forge_db::pause_point!("username_holds.claimed");
    let now = clock.now(&locked).map_err(AccountStoreError::Clock)?;
    Ok(if locked.into_row().held_until == DateTime::UNIX_EPOCH {
        Claim::Free(now)
    } else {
        Claim::Held
    })
}

/// Holds `username`, which this transaction claimed, until `until`.
pub(super) async fn hold(
    txn: &impl InTransaction,
    username: &str,
    until: DateTime<Utc>,
) -> Result<()> {
    let held = Entity::update_many()
        .col_expr(Column::HeldUntil, sea_orm::sea_query::Expr::value(until))
        .filter(Column::Username.eq(username))
        .exec(txn)
        .await?
        .rows_affected;
    if held == 1 {
        Ok(())
    } else {
        Err(AccountStoreError::ClaimLost)
    }
}

impl AccountStore {
    /// Deletes up to `limit` username holds that have expired, and the placeholders every
    /// `create` leaves, in batches of at most 256 rows, each its own transaction, and returns how
    /// many it deleted. Run it periodically, with the other upkeep: the table then holds the live
    /// holds, plus a row for each registration since the last run.
    ///
    /// A batch reads its candidates without a lock, then, in its transaction, locks those no one
    /// holds in key order (one primary-key lookup each, `SKIP LOCKED`), and deletes by primary key
    /// those whose expiry is still the one it selected. So it waits for no registration, and a
    /// name held again meanwhile keeps its hold. On `MySQL` (repeatable read) the lookup of a
    /// candidate deleted since the read takes a gap lock until the batch commits, which a claim
    /// of a name in that gap waits for: briefly, as the batch locks nothing else.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Clock`] and [`AccountStoreError::Database`]; batches deleted before an
    /// error stay deleted.
    pub async fn delete_expired_holds(&self, limit: NonZeroU32) -> Result<u64> {
        let now = self
            .clock()
            .now_unlocked(WaitBound::RowLocksOf(
                "a registration that claimed the name before its hold expired",
            ))
            .map_err(AccountStoreError::Clock)?;
        self.delete_holds_expired_by(now, limit).await
    }

    /// [`Self::delete_expired_holds`], judging expiry by `now`: the removal of accounts that never
    /// activated reads one time for the holds and the accounts of its run.
    pub(crate) async fn delete_holds_expired_by(
        &self,
        now: DateTime<Utc>,
        limit: NonZeroU32,
    ) -> Result<u64> {
        let mut deleted = 0_u64;
        let mut left = limit.get();
        while left > 0 {
            let batch = left.min(BATCH);
            let candidates: Vec<(String, DateTime<Utc>)> = Entity::find()
                .select_only()
                .column(Column::Username)
                .column(Column::HeldUntil)
                .filter(Column::HeldUntil.lte(now))
                .order_by_asc(Column::HeldUntil)
                .limit(u64::from(batch))
                .into_tuple()
                .all(self.connection())
                .await?;
            aster_forge_db::pause_point!("username_holds.expired_selected");
            let last = u32::try_from(candidates.len()).is_ok_and(|found| found < batch);
            let removed = delete_batch(self.connection(), candidates).await?;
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
            "expired username holds deleted"
        );
        Ok(deleted)
    }
}

/// Locks the candidates no one holds, in key order, and deletes those still as selected, in one
/// transaction.
async fn delete_batch(
    db: &DatabaseConnection,
    mut candidates: Vec<(String, DateTime<Utc>)>,
) -> Result<u64> {
    if candidates.is_empty() {
        return Ok(0);
    }
    candidates.sort_unstable();
    with_transaction(db, async |txn| -> Result<u64> {
        let locking = lock::supports_row_locks(txn.get_database_backend());
        let mut removed = 0;
        for (username, selected) in &candidates {
            let mut select = Entity::find().filter(Column::Username.eq(username.as_str()));
            if locking {
                select = select.lock_with_behavior(LockType::Update, LockBehavior::SkipLocked);
            }
            // Still as selected: a hold since the select moved `held_until` forward, never back
            // to the selected value.
            let Some(Model { held_until, .. }) = select.one(txn).await? else {
                continue;
            };
            if held_until != *selected {
                continue;
            }
            removed += Entity::delete_many()
                .filter(Column::Username.eq(username.as_str()))
                .exec(txn)
                .await?
                .rows_affected;
        }
        Ok(removed)
    })
    .await
}
