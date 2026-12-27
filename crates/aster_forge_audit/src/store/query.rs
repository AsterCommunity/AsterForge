//! The reads: counts over a time range, the cursor listing in any order, and the created-at
//! range scan.

use aster_forge_api::{CursorPage, PageLimit, SortOrder};
use aster_forge_db::DbError;
use aster_forge_utils::idempotency_key::IdempotencyKey;
use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, Condition, EntityTrait, ExprTrait, PaginatorTrait, QueryFilter, QuerySelect,
    sea_query::Expr,
};

use super::batch::derived_key_text;
use super::digest::{RequestFields, request_digest};
use super::entity::{Column, Entity};
use super::order::keyset;
use super::{
    AuditLogCursor, AuditLogEntry, AuditLogOrder, AuditLogSortKey, AuditLogStore, AuditRecord,
    Result, database,
};

/// The largest page [`AuditLogStore::find_created_between`] returns.
const SCAN_LIMIT_MAX: u64 = 1000;
/// The range scan's order: oldest first.
const CREATED_AT_ASC: AuditLogOrder = AuditLogOrder {
    key: AuditLogSortKey::CreatedAt,
    direction: SortOrder::Asc,
};

/// The filters products apply to audit logs, shared by [`AuditLogQuery`] (the cursor listing)
/// and [`AuditLogStore::export_csv`](super::AuditLogStore::export_csv). Every filter that is set
/// must match; the default matches every row.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AuditLogFilter<'a> {
    /// Optional actor user id filter.
    pub user_id: Option<i64>,
    /// Optional action wire value filter.
    pub action: Option<&'a str>,
    /// Optional entity type wire value filter.
    pub entity_type: Option<&'a str>,
    /// Optional entity id filter.
    pub entity_id: Option<i64>,
    /// Optional inclusive lower created-at bound.
    pub after: Option<DateTime<Utc>>,
    /// Optional inclusive upper created-at bound.
    pub before: Option<DateTime<Utc>>,
}

impl AuditLogFilter<'_> {
    /// The filter as a condition, owning its values.
    pub(crate) fn condition(&self) -> Condition {
        let mut condition = Condition::all();
        if let Some(user_id) = self.user_id {
            condition = condition.add(Column::UserId.eq(user_id));
        }
        if let Some(action) = self.action {
            condition = condition.add(Column::Action.eq(action));
        }
        if let Some(entity_type) = self.entity_type {
            condition = condition.add(Column::EntityType.eq(entity_type));
        }
        if let Some(entity_id) = self.entity_id {
            condition = condition.add(Column::EntityId.eq(entity_id));
        }
        if let Some(after) = self.after {
            condition = condition.add(Column::CreatedAt.gte(after));
        }
        if let Some(before) = self.before {
            condition = condition.add(Column::CreatedAt.lte(before));
        }
        condition
    }
}

/// The largest page [`AuditLogStore::find_with_filters_cursor`] returns: a larger
/// [`AuditLogQuery::limit`] is cut to it. A product's route clamps the client's `limit` to it too
/// (`LimitQuery::limit_or(default, PAGE_LIMIT_MAX)`), so the two never disagree.
pub const PAGE_LIMIT_MAX: u64 = 200;

/// One page of [`AuditLogStore::find_with_filters_cursor`] in any [`AuditLogOrder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditLogQuery<'a> {
    /// The rows to list.
    pub filter: AuditLogFilter<'a>,
    /// The order of the rows; the default is newest first.
    pub order: AuditLogOrder,
    /// Requested page size; a larger one than [`PAGE_LIMIT_MAX`] is cut to it.
    pub limit: PageLimit,
    /// Where the page starts: `None` for the first page, else the previous page's
    /// [`CursorPage::next_cursor`], which must be a position in `order`.
    pub cursor: Option<&'a AuditLogCursor>,
}

/// Why [`AuditLogStore::find_with_filters_cursor`] failed.
///
/// `Display` is fixed text; [`Self::Database`] keeps the `DbError` as its `source()`.
#[derive(Debug, thiserror::Error)]
pub enum AuditLogQueryError {
    /// The cursor is a position in another order than the query's (a client that changed the
    /// sort but kept its cursor). Refused before the database is read; a product answers it as
    /// a bad request.
    #[error("the audit log cursor belongs to a different order than the query")]
    CursorOrderMismatch {
        /// The order the cursor was made in.
        cursor: AuditLogOrder,
        /// The order the query asked for.
        query: AuditLogOrder,
    },
    /// A database operation failed. The `DbError` (its `source()`) carries Forge's
    /// classification.
    #[error("the audit log query failed")]
    Database(#[from] DbError),
}

/// `created_at` in `[start, end)`.
fn created_between(start: DateTime<Utc>, end: DateTime<Utc>) -> Condition {
    Condition::all()
        .add(Column::CreatedAt.gte(start))
        .add(Column::CreatedAt.lt(end))
}

impl AuditLogStore {
    /// The row holding `key`, the key's position in the idempotency contract: a create that used
    /// it either stored that row or found it ([`AuditLogCreateOutcome`](super::AuditLogCreateOutcome)).
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn find_by_idempotency_key(
        &self,
        key: &IdempotencyKey,
    ) -> Result<Option<AuditLogEntry>> {
        Entity::find()
            .filter(Column::IdempotencyKey.eq(key.as_str()))
            .one(&self.db)
            .await
            .map_err(database)
            .map(|row| row.map(AuditLogEntry::from))
    }

    /// The stored row of a writer-accepted `record`: the row under its idempotency key when
    /// that row holds the same request content, or the row under a derived conflict key the
    /// writer stores an entry with when its key belongs to a different request (#457); the
    /// writer derives again when that key is taken too, and this lookup follows the same chain.
    /// A row under any key in the chain is returned only when its request digest equals the
    /// record's; `None` when the chain ends at a missing key. A record the writer may have
    /// stored before a lost answer is found without scanning a time range.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn find_record(&self, record: &AuditRecord) -> Result<Option<AuditLogEntry>> {
        let request = record.request();
        let digest = request_digest(&RequestFields {
            user_id: request.user_id,
            action: &request.action,
            entity_type: &request.entity_type,
            entity_id: request.entity_id,
            entity_name: request.entity_name.as_deref(),
            details: request.details.as_deref(),
            ip_address: request.ip_address.as_deref(),
            user_agent: request.user_agent.as_deref(),
        });
        let mut key = request.idempotency_key.as_str().to_owned();
        loop {
            let row = Entity::find()
                .filter(Column::IdempotencyKey.eq(key.as_str()))
                .one(&self.db)
                .await
                .map_err(database)?;
            let Some(row) = row else {
                return Ok(None);
            };
            if row.request_digest.as_slice() == digest.as_slice() {
                return Ok(Some(AuditLogEntry::from(row)));
            }
            key = derived_key_text(&key, &digest);
        }
    }

    /// Counts rows created in `[start, end)`.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn count_created_between(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<u64> {
        Entity::find()
            .filter(created_between(start, end))
            .count(&self.db)
            .await
            .map_err(database)
    }

    /// Counts rows for any of the supplied action wire values in `[start, end)`.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn count_created_between_with_actions(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        actions: &[&str],
    ) -> Result<u64> {
        if actions.is_empty() {
            return Ok(0);
        }
        Entity::find()
            .filter(created_between(start, end))
            .filter(Column::Action.is_in(actions.iter().copied()))
            .count(&self.db)
            .await
            .map_err(database)
    }

    /// Counts distinct positive user ids for any supplied action wire value in `[start, end)`.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn count_distinct_users_created_between_with_actions(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        actions: &[&str],
    ) -> Result<u64> {
        if actions.is_empty() {
            return Ok(0);
        }
        let count = Entity::find()
            .select_only()
            .column_as(
                Expr::col(Column::UserId).count_distinct(),
                "distinct_user_count",
            )
            .filter(created_between(start, end))
            .filter(Column::Action.is_in(actions.iter().copied()))
            .filter(Column::UserId.gt(0))
            .into_tuple::<i64>()
            .one(&self.db)
            .await
            .map_err(database)?
            .unwrap_or(0);

        // `COUNT(DISTINCT ..)` is never negative.
        Ok(u64::try_from(count).unwrap_or(0))
    }

    /// One page of the audit logs matching `query.filter`, in `query.order`, continuing after
    /// `query.cursor`.
    ///
    /// The total and the page are read in one read-only snapshot
    /// (`aster_forge_db::transaction::with_read_snapshot`), so they describe the same committed
    /// state: a row written concurrently is in both or in neither. Across pages the listing is
    /// keyset-paged: each page reads the rows committed when it runs, strictly after the
    /// cursor, so no row is listed twice, and every row committed before the first page and not
    /// deleted since is listed once. A row committed between pages appears only when it sorts
    /// after the cursor.
    ///
    /// # Errors
    ///
    /// [`AuditLogQueryError::CursorOrderMismatch`] when the cursor is a position in another
    /// order, and [`AuditLogQueryError::Database`] when the database operation fails.
    pub async fn find_with_filters_cursor(
        &self,
        query: AuditLogQuery<'_>,
    ) -> std::result::Result<CursorPage<AuditLogEntry, AuditLogCursor>, AuditLogQueryError> {
        if let Some(cursor) = query.cursor
            && cursor.order() != query.order
        {
            return Err(AuditLogQueryError::CursorOrderMismatch {
                cursor: cursor.order(),
                query: query.order,
            });
        }
        let condition = query.filter.condition();
        let limit = query.limit.at_most(PAGE_LIMIT_MAX);
        let count = Entity::find().filter(condition.clone());
        let page = keyset(condition, query.order, query.cursor).limit(limit.overfetch());

        aster_forge_db::transaction::with_read_snapshot(&self.db, async |snapshot| {
            let total = count.count(snapshot).await.map_err(DbError::from)?;
            // Test hook: a write committed here must not reach the page read below.
            aster_forge_db::pause_point!("audit_log_cursor.after_count");
            let items = page
                .all(snapshot)
                .await
                .map_err(DbError::from)?
                .into_iter()
                .map(AuditLogEntry::from)
                .collect();
            Ok(CursorPage::from_overfetch(items, total, limit, |last| {
                AuditLogCursor::at(query.order, last)
            }))
        })
        .await
    }

    /// The rows created in `[start, end)` after `after`, oldest first by `(created_at, id)`: at
    /// most `limit` of them, clamped to `1..=1000`. Pass the last entry of the previous page as
    /// `after` (`None` for the first); an empty page ends the scan.
    ///
    /// This is the scan for aggregating a time range in bounded memory. Unlike
    /// [`Self::find_with_filters_cursor`] it counts nothing and opens no snapshot: each page is
    /// one keyset query reading the rows committed when it runs. No row is returned twice, and
    /// every row in the range committed before the scan began and not deleted since is returned
    /// once; a row committed during the scan is returned only when it sorts after the last entry
    /// already returned. Entries are returned whole: a row holds
    /// at most 64 KiB of details, so a page's memory is bounded by `limit`.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn find_created_between(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        after: Option<&AuditLogEntry>,
        limit: u64,
    ) -> Result<Vec<AuditLogEntry>> {
        let cursor = after.map(|entry| AuditLogCursor::at(CREATED_AT_ASC, entry));
        let rows = keyset(created_between(start, end), CREATED_AT_ASC, cursor.as_ref())
            .limit(limit.clamp(1, SCAN_LIMIT_MAX))
            .all(&self.db)
            .await
            .map_err(database)?;
        Ok(rows.into_iter().map(AuditLogEntry::from).collect())
    }
}
