//! Deleting ended sessions and expired pending sign-ins without waiting for anyone, and without
//! locking live ones.

use std::collections::BTreeSet;
use std::num::NonZeroU32;

use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_db::transaction::with_transaction;
use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait as _, Condition, DatabaseConnection, EntityTrait, QueryFilter as _,
    QueryOrder as _, QuerySelect as _,
};

use super::entity as session;
use crate::accounts::entity::pending_sign_in as pending;
use crate::accounts::{AccountStoreError, Result};

/// Rows deleted per batch, each batch its own transaction.
const BATCH: u32 = 256;

/// A table of rows that belong to an account and end for good: what the cleanup deletes.
trait Ended: EntityTrait {
    /// The table, for the log.
    const TABLE: &'static str;
    /// Which table, for its pause points.
    const KIND: Table;
    /// The primary key, a string.
    fn id() -> Self::Column;
    /// The account the row belongs to.
    fn account() -> Self::Column;
    /// Ended at `now`; an ended row never becomes live again.
    fn ended(now: DateTime<Utc>) -> Condition;
}

/// The tables the cleanup deletes from.
#[derive(Clone, Copy)]
enum Table {
    Sessions,
    Pending,
}

impl Ended for session::Entity {
    const TABLE: &'static str = crate::SESSIONS_TABLE;
    const KIND: Table = Table::Sessions;

    fn id() -> session::Column {
        session::Column::Id
    }

    fn account() -> session::Column {
        session::Column::AccountId
    }

    /// Revoked, or past its refresh expiry: a revoked row stays revoked, and an expired one can no
    /// longer be refreshed.
    fn ended(now: DateTime<Utc>) -> Condition {
        Condition::any()
            .add(session::Column::RevokedAt.is_not_null())
            .add(session::Column::RefreshExpiresAt.lte(now))
    }
}

impl Ended for pending::Entity {
    const TABLE: &'static str = crate::PENDING_SIGN_INS_TABLE;
    const KIND: Table = Table::Pending;

    fn id() -> pending::Column {
        pending::Column::Id
    }

    fn account() -> pending::Column {
        pending::Column::AccountId
    }

    /// Past its expiry: a continuation refuses it.
    fn ended(now: DateTime<Utc>) -> Condition {
        Condition::all().add(pending::Column::ExpiresAt.lte(now))
    }
}

/// Deletes up to `limit` ended sessions, then up to `limit` expired pending sign-ins; returns how
/// many rows in all.
pub(super) async fn delete_expired(
    db: &DatabaseConnection,
    clock: &Clock,
    limit: NonZeroU32,
) -> Result<u64> {
    let now = clock
        .now_unlocked(WaitBound::NoLock)
        .map_err(AccountStoreError::Clock)?;
    let sessions = delete_ended::<session::Entity>(db, now, limit).await?;
    let pending = delete_ended::<pending::Entity>(db, now, limit).await?;
    Ok(sessions + pending)
}

/// Deletes up to `limit` ended rows of `E` in id order, in batches.
///
/// A batch reads its candidates without a lock, then, in its transaction, locks their accounts
/// that no one else holds (`SKIP LOCKED`, one primary-key lookup each) and deletes those
/// accounts' candidates still there by primary key, the ended condition checked again. So it takes the account before the row like every other
/// path, waits for no one, and locks no live row and no range: a sign-in or a refresh of another
/// account never waits for it. An account someone holds is left for the next run.
async fn delete_ended<E: Ended>(
    db: &DatabaseConnection,
    now: DateTime<Utc>,
    limit: NonZeroU32,
) -> Result<u64> {
    let mut deleted = 0_u64;
    let mut left = u64::from(limit.get());
    while left > 0 {
        let batch = left.min(u64::from(BATCH));
        let candidates: Vec<(String, i64)> = E::find()
            .select_only()
            .column(E::id())
            .column(E::account())
            .filter(E::ended(now))
            .order_by_asc(E::id())
            .limit(batch)
            .into_tuple()
            .all(db)
            .await?;
        match E::KIND {
            Table::Sessions => aster_forge_db::pause_point!("sessions_cleanup.selected"),
            Table::Pending => aster_forge_db::pause_point!("pending_cleanup.selected"),
        }
        let last = usize::try_from(batch).is_ok_and(|batch| candidates.len() < batch);
        let removed = delete_batch::<E>(db, now, candidates).await?;
        deleted += removed;
        if last || removed == 0 {
            break;
        }
        left = left.saturating_sub(removed);
    }
    aster_forge_logging::debug!(
        table = E::TABLE,
        deleted,
        limit = limit.get(),
        "ended rows deleted"
    );
    Ok(deleted)
}

/// Locks the candidates' accounts no one holds and deletes their candidates, in one transaction.
async fn delete_batch<E: Ended>(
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
        let present: Vec<String> = E::find()
            .select_only()
            .column(E::id())
            .filter(E::id().is_in(ids))
            .into_tuple()
            .all(txn)
            .await?;
        if present.is_empty() {
            return Ok(0);
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR2: an auth store write to convert to KeyOrdered or a one-row helper"
        )]
        let removed = E::delete_many()
            .filter(E::id().is_in(present))
            .filter(E::ended(now))
            .exec(txn)
            .await?;
        match E::KIND {
            Table::Sessions => aster_forge_db::pause_point!("sessions_cleanup.deleted"),
            Table::Pending => aster_forge_db::pause_point!("pending_cleanup.deleted"),
        }
        Ok(removed.rows_affected)
    })
    .await
}
