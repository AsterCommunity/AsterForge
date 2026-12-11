//! The one walk over candidate rows that claims and retention share: keyset pages of ids, each
//! row locked with `SKIP LOCKED` and decoded on its own.

#![cfg_attr(
    not(all(test, feature = "migrations")),
    expect(
        dead_code,
        reason = "the queue handle (#695 PR 2) is the store's caller; until then only the tests are"
    )
)]

use std::collections::VecDeque;

use aster_forge_db::is_row_decode_failure;
use aster_forge_db::lock::{LockedOne, LockingSelect as _};
use aster_forge_db::transaction::InTransaction;
use sea_orm::sea_query::{Expr, ExprTrait as _, Query, SimpleExpr, SubQueryStatement};
use sea_orm::{
    ColumnTrait as _, Condition, EntityTrait as _, QueryFilter as _, QueryOrder as _,
    QuerySelect as _,
};

use super::entity::task::{Column, Entity};
use super::row::{StoredTask, UndecodableTask};
use super::{Result, database};

/// The most candidates one claim or purge passes over (held by another transaction, refused by
/// the lifecycle, or undecodable) before it stops looking: a lane full of such rows ends the
/// claim instead of scanning the whole table. Checked before each row.
pub(super) const MAX_PASSED_OVER: usize = 256;

/// Ids read per page, at least.
const CANDIDATE_PAGE: usize = 32;

/// The candidates of one claim or purge, in `(key, id)` order: rows matching `filter`, read as
/// pages of ids, each page after the last row passed over (keyset: compared with that row's key
/// and id as the database holds them, in a subquery, so no time is decoded to page and no list of
/// ids is bound). A row the caller took leaves `filter` (a claimed task holds a live lease, a
/// purged one is gone), so the next page starts after the last row it did not take. A row moved
/// or deleted by another transaction since makes the walk skip or revisit a few rows, or end
/// early, at most for this claim or purge (revisits count toward [`MAX_PASSED_OVER`]).
///
/// Each id is locked with `SKIP LOCKED` and its row decoded alone: a row another transaction
/// holds, or one that does not decode ([`StoredTask::decode`], or a value the driver cannot read,
/// [`is_row_decode_failure`]), is passed over and the walk goes on. The page's `filter` (with
/// [`super::row::decodable`]) only keeps such rows out of the way; nothing depends on it.
pub(super) struct Candidates {
    filter: Condition,
    key: Column,
    /// The last id passed over: the next page starts after its row.
    after: Option<i64>,
    /// The id of the candidate in hand.
    current: Option<i64>,
    page: VecDeque<i64>,
    exhausted: bool,
    passed_over: usize,
    undecodable: Vec<UndecodableTask>,
}

impl Candidates {
    /// The rows matching `filter`, oldest `key` first.
    pub(super) fn new(filter: Condition, key: Column) -> Self {
        Self {
            filter,
            key,
            after: None,
            current: None,
            page: VecDeque::new(),
            exhausted: false,
            passed_over: 0,
            undecodable: Vec::new(),
        }
    }

    /// The next candidate, locked in `txn` and decoded; `None` when there is none left or the
    /// walk passed over [`MAX_PASSED_OVER`]. `wanted` sizes the next page read.
    ///
    /// # Errors
    ///
    /// [`super::TaskStoreError::Database`] when a statement fails (never for a row that does not
    /// decode).
    pub(super) async fn next(
        &mut self,
        txn: &impl InTransaction,
        wanted: usize,
    ) -> Result<Option<StoredTask>> {
        while self.passed_over < MAX_PASSED_OVER {
            let Some(id) = self.next_id(txn, wanted).await? else {
                return Ok(None);
            };
            match Entity::find_by_id(id).one_for_update_skip_locked(txn).await {
                Ok(LockedOne::Found(row)) => match StoredTask::decode(row.into_row()) {
                    Ok(task) => return Ok(Some(task)),
                    Err(undecodable) => self.set_aside(undecodable),
                },
                // Held by another transaction, or gone since the page.
                Ok(LockedOne::Absent) => self.pass_over(),
                Err(error) if is_row_decode_failure(&error) => {
                    self.set_aside(UndecodableTask::unreadable(id));
                }
                Err(error) => return Err(database(error)),
            }
        }
        Ok(None)
    }

    /// Counts the candidate in hand as not taken (the lifecycle refused it, another transaction
    /// holds it, or it does not decode): the next page starts after it.
    pub(super) fn pass_over(&mut self) {
        self.passed_over = self.passed_over.saturating_add(1);
        self.after = self.current;
    }

    /// The candidates passed over because they do not decode.
    pub(super) fn undecodable(&self) -> &[UndecodableTask] {
        &self.undecodable
    }

    fn set_aside(&mut self, task: UndecodableTask) {
        self.undecodable.push(task);
        self.pass_over();
    }

    /// The next id, reading a page when the last one is used up.
    async fn next_id(&mut self, txn: &impl InTransaction, wanted: usize) -> Result<Option<i64>> {
        if self.page.is_empty() && !self.exhausted {
            let mut page = Entity::find()
                .select_only()
                .column(Column::Id)
                .filter(self.filter.clone());
            if let Some(after) = self.after {
                page = page.filter(after_row(self.key, after));
            }
            let ids: Vec<i64> = page
                .order_by_asc(self.key)
                .order_by_asc(Column::Id)
                .limit(u64::try_from(wanted.max(CANDIDATE_PAGE)).unwrap_or(u64::MAX))
                .into_tuple()
                .all(txn)
                .await
                .map_err(database)?;
            self.exhausted = ids.is_empty();
            self.page.extend(ids);
        }
        self.current = self.page.pop_front();
        Ok(self.current)
    }
}

/// Rows after the row `id` in `(key, id)` order: `(key, id) > (SELECT key, id … WHERE id = ?)`,
/// compared by the database, so the key is never decoded.
fn after_row(key: Column, id: i64) -> SimpleExpr {
    let last = Query::select()
        .columns([key, Column::Id])
        .from(Entity)
        .and_where(Column::Id.eq(id))
        .to_owned();
    Expr::tuple([Expr::col((Entity, key)), Expr::col((Entity, Column::Id))]).gt(
        SimpleExpr::SubQuery(None, Box::new(SubQueryStatement::SelectStatement(last))),
    )
}
