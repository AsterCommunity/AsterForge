//! The reads: counts over a time range, and the cursor query.

use aster_forge_api::CursorSlice;
use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, Condition, EntityTrait, ExprTrait, PaginatorTrait, QueryFilter, QueryOrder,
    QuerySelect, sea_query::Expr,
};

use super::entity::{Column, Entity};
use super::{AuditLogEntry, AuditLogStore, Result, database};

/// Product-neutral cursor query for audit logs sorted by `(created_at, id)` descending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditLogQuery<'a> {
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
    /// Requested page size. Clamped to `1..=200`.
    pub limit: u64,
    /// Cursor from the previous page, encoded as `(created_at, id)`.
    pub cursor: Option<(DateTime<Utc>, i64)>,
}

impl AuditLogStore {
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
            .filter(Column::CreatedAt.gte(start))
            .filter(Column::CreatedAt.lt(end))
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
            .filter(Column::CreatedAt.gte(start))
            .filter(Column::CreatedAt.lt(end))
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
            .filter(Column::CreatedAt.gte(start))
            .filter(Column::CreatedAt.lt(end))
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

    /// Finds audit logs with shared cursor filtering, newest first.
    ///
    /// The total and the page are read in one read-only snapshot
    /// (`aster_forge_db::transaction::with_read_snapshot`), so they describe the same committed
    /// state: a row written concurrently is in both or in neither.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn find_with_filters_cursor(
        &self,
        query: AuditLogQuery<'_>,
    ) -> Result<CursorSlice<AuditLogEntry>> {
        let mut statement = Entity::find();
        let limit = query.limit.clamp(1, 200);

        if let Some(user_id) = query.user_id {
            statement = statement.filter(Column::UserId.eq(user_id));
        }
        if let Some(action) = query.action {
            statement = statement.filter(Column::Action.eq(action));
        }
        if let Some(entity_type) = query.entity_type {
            statement = statement.filter(Column::EntityType.eq(entity_type));
        }
        if let Some(entity_id) = query.entity_id {
            statement = statement.filter(Column::EntityId.eq(entity_id));
        }
        if let Some(after) = query.after {
            statement = statement.filter(Column::CreatedAt.gte(after));
        }
        if let Some(before) = query.before {
            statement = statement.filter(Column::CreatedAt.lte(before));
        }
        let count = statement.clone();
        if let Some((created_at, id)) = query.cursor {
            statement = statement.filter(
                Condition::any().add(Column::CreatedAt.lt(created_at)).add(
                    Condition::all()
                        .add(Column::CreatedAt.eq(created_at))
                        .add(Column::Id.lt(id)),
                ),
            );
        }
        let page = statement
            .order_by_desc(Column::CreatedAt)
            .order_by_desc(Column::Id)
            .limit(limit.saturating_add(1));

        aster_forge_db::transaction::with_read_snapshot(&self.db, async |snapshot| {
            let total = count.count(snapshot).await.map_err(database)?;
            // Test hook: a write committed here must not reach the page read below.
            aster_forge_db::pause_point!("audit_log_cursor.after_count");
            let items = page
                .all(snapshot)
                .await
                .map_err(database)?
                .into_iter()
                .map(AuditLogEntry::from)
                .collect();
            Ok(CursorSlice::from_overfetch(items, total, limit))
        })
        .await
    }
}
