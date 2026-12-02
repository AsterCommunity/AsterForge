//! Snapshot-bounded keyset pages for streaming audit log exports.
//!
//! An export first takes a snapshot: the largest matching id and the number of matching rows up
//! to it. Every page is bounded by that id, and pages continue from the previous page's last row
//! (keyset pagination, never `OFFSET`), so memory and per-page cost stay bounded however large
//! the export is.
//!
//! Ids are allocated before commit, so on `PostgreSQL` and `MySQL` a row with a smaller id can
//! commit after the snapshot and still fall under the bound. Run the snapshot and every page on
//! one connection from [`crate::transaction::begin_read_snapshot`] (as `aster_forge_audit`'s CSV
//! export does): all of them then see the same committed state and the row count is exact.
//!
//! Ordering is total: every sort key is followed by `id` in the same direction. Nullable sort
//! keys order `NULL` last in both directions.

use aster_forge_utils::correlation::CorrelationId;
use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder,
    QuerySelect, Select,
};

use super::{AuditLogEntry, Column, Entity};
use crate::sort::{SortOrder, order_by_column_with_id, order_by_id};

/// Filters shared by audit log listings and exports. All present filters must match.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditLogFilters {
    /// Actor user id.
    pub user_id: Option<i64>,
    /// Exact action wire value.
    pub action: Option<String>,
    /// Exact entity type wire value.
    pub entity_type: Option<String>,
    /// Entity id.
    pub entity_id: Option<i64>,
    /// Correlation id.
    pub correlation_id: Option<CorrelationId>,
    /// Inclusive lower created-at bound.
    pub after: Option<DateTime<Utc>>,
    /// Inclusive upper created-at bound.
    pub before: Option<DateTime<Utc>>,
}

/// Sort key of an audit log listing or export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuditLogSort {
    /// Row id.
    Id,
    /// Creation time, then id.
    #[default]
    CreatedAt,
    /// Actor user id, then id.
    UserId,
    /// Action wire value, then id.
    Action,
    /// Entity type wire value, then id.
    EntityType,
    /// Entity display name (`NULL` last), then id.
    EntityName,
    /// Client IP (`NULL` last), then id.
    IpAddress,
}

/// Sort key and direction of an audit log listing or export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditLogOrder {
    /// Sort key.
    pub sort: AuditLogSort,
    /// Direction of the sort key and of the `id` tiebreaker.
    pub order: SortOrder,
}

impl Default for AuditLogOrder {
    /// Newest first.
    fn default() -> Self {
        Self {
            sort: AuditLogSort::CreatedAt,
            order: SortOrder::Desc,
        }
    }
}

/// Consistency boundary of one export run; exact when taken and paged inside one read snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditLogExportSnapshot {
    /// Largest matching id when the export started; later rows are excluded.
    pub max_id: i64,
    /// Matching rows up to `max_id` when the export started.
    pub total: u64,
}

fn apply_filters(mut query: Select<Entity>, filters: &AuditLogFilters) -> Select<Entity> {
    if let Some(user_id) = filters.user_id {
        query = query.filter(Column::UserId.eq(user_id));
    }
    if let Some(action) = filters.action.as_deref() {
        query = query.filter(Column::Action.eq(action));
    }
    if let Some(entity_type) = filters.entity_type.as_deref() {
        query = query.filter(Column::EntityType.eq(entity_type));
    }
    if let Some(entity_id) = filters.entity_id {
        query = query.filter(Column::EntityId.eq(entity_id));
    }
    if let Some(correlation_id) = &filters.correlation_id {
        query = query.filter(Column::CorrelationId.eq(correlation_id.as_str()));
    }
    if let Some(after) = filters.after {
        query = query.filter(Column::CreatedAt.gte(after));
    }
    if let Some(before) = filters.before {
        query = query.filter(Column::CreatedAt.lte(before));
    }
    query
}

/// Takes the snapshot of an export run, or `None` when nothing matches.
///
/// # Errors
///
/// Returns an error when the database operation fails.
pub async fn audit_log_export_snapshot<C>(
    db: &C,
    filters: &AuditLogFilters,
) -> crate::Result<Option<AuditLogExportSnapshot>>
where
    C: ConnectionTrait,
{
    let max_id = apply_filters(Entity::find(), filters)
        .select_only()
        .column(Column::Id)
        .order_by_desc(Column::Id)
        .limit(1)
        .into_tuple::<i64>()
        .one(db)
        .await
        .map_err(crate::DbError::from)?;
    let Some(max_id) = max_id else {
        return Ok(None);
    };
    let total = apply_filters(Entity::find(), filters)
        .filter(Column::Id.lte(max_id))
        .count(db)
        .await
        .map_err(crate::DbError::from)?;
    Ok(Some(AuditLogExportSnapshot { max_id, total }))
}

/// Returns the next page of an export run, strictly after `cursor` in export order.
///
/// Pass `None` for the first page and the last row of the previous page afterwards. `limit` is
/// clamped to at least 1.
///
/// # Errors
///
/// Returns an error when the database operation fails.
pub async fn find_audit_log_export_page<C>(
    db: &C,
    filters: &AuditLogFilters,
    order: AuditLogOrder,
    snapshot: AuditLogExportSnapshot,
    cursor: Option<&AuditLogEntry>,
    limit: u64,
) -> crate::Result<Vec<AuditLogEntry>>
where
    C: ConnectionTrait,
{
    let mut query = apply_filters(Entity::find(), filters).filter(Column::Id.lte(snapshot.max_id));
    if let Some(cursor) = cursor {
        query = query.filter(cursor_condition(cursor, order));
    }
    Ok(apply_order(query, order)
        .limit(limit.max(1))
        .all(db)
        .await
        .map_err(crate::DbError::from)?
        .into_iter()
        .map(AuditLogEntry::from)
        .collect())
}

/// One page of an offset-paginated audit log listing.
#[derive(Debug, Clone, PartialEq)]
pub struct AuditLogPage {
    /// Entries of this page, in the requested order.
    pub items: Vec<AuditLogEntry>,
    /// Entries matching the filters across all pages.
    pub total: u64,
}

/// Lists audit log entries for an admin page: filtered, ordered by `order` (ties broken by
/// `id` in the same direction, nullable keys last), skipping `offset` entries.
///
/// `limit` is clamped to `1..=200`. Deep offsets cost a scan of every skipped row; exports use
/// the snapshot-bounded keyset pages instead.
///
/// # Errors
///
/// Returns an error when the database operation fails.
pub async fn find_audit_logs_page<C>(
    db: &C,
    filters: &AuditLogFilters,
    order: AuditLogOrder,
    limit: u64,
    offset: u64,
) -> crate::Result<AuditLogPage>
where
    C: ConnectionTrait,
{
    let query = apply_filters(Entity::find(), filters);
    let total = query
        .clone()
        .count(db)
        .await
        .map_err(crate::DbError::from)?;
    let items = apply_order(query, order)
        .limit(limit.clamp(1, 200))
        .offset(offset)
        .all(db)
        .await
        .map_err(crate::DbError::from)?
        .into_iter()
        .map(AuditLogEntry::from)
        .collect();
    Ok(AuditLogPage { items, total })
}

fn apply_order(mut query: Select<Entity>, order: AuditLogOrder) -> Select<Entity> {
    let column = match order.sort {
        AuditLogSort::Id => return order_by_id(query, Column::Id, order.order),
        AuditLogSort::CreatedAt => Column::CreatedAt,
        AuditLogSort::UserId => Column::UserId,
        AuditLogSort::Action => Column::Action,
        AuditLogSort::EntityType => Column::EntityType,
        AuditLogSort::EntityName => {
            query = query.order_by_asc(Column::EntityName.is_null());
            Column::EntityName
        }
        AuditLogSort::IpAddress => {
            query = query.order_by_asc(Column::IpAddress.is_null());
            Column::IpAddress
        }
    };
    order_by_column_with_id(query, column, order.order, Column::Id)
}

fn id_after(id: i64, order: SortOrder) -> Condition {
    match order {
        SortOrder::Asc => Condition::all().add(Column::Id.gt(id)),
        SortOrder::Desc => Condition::all().add(Column::Id.lt(id)),
    }
}

fn non_null_after<V>(column: Column, value: V, id: i64, order: SortOrder) -> Condition
where
    V: Clone + Into<sea_orm::Value>,
{
    let ordered_after = match order {
        SortOrder::Asc => column.gt(value.clone()),
        SortOrder::Desc => column.lt(value.clone()),
    };
    Condition::any().add(ordered_after).add(
        Condition::all()
            .add(column.eq(value))
            .add(id_after(id, order)),
    )
}

fn nullable_after(column: Column, value: Option<&str>, id: i64, order: SortOrder) -> Condition {
    let Some(value) = value else {
        // NULLs sort last: only later NULL rows remain.
        return Condition::all()
            .add(column.is_null())
            .add(id_after(id, order));
    };
    let ordered_after = match order {
        SortOrder::Asc => column.gt(value),
        SortOrder::Desc => column.lt(value),
    };
    Condition::any()
        .add(column.is_null())
        .add(ordered_after)
        .add(
            Condition::all()
                .add(column.eq(value))
                .add(id_after(id, order)),
        )
}

fn cursor_condition(cursor: &AuditLogEntry, order: AuditLogOrder) -> Condition {
    let direction = order.order;
    match order.sort {
        AuditLogSort::Id => id_after(cursor.id, direction),
        AuditLogSort::CreatedAt => {
            non_null_after(Column::CreatedAt, cursor.created_at, cursor.id, direction)
        }
        AuditLogSort::UserId => {
            non_null_after(Column::UserId, cursor.user_id, cursor.id, direction)
        }
        AuditLogSort::Action => {
            non_null_after(Column::Action, cursor.action.as_str(), cursor.id, direction)
        }
        AuditLogSort::EntityType => non_null_after(
            Column::EntityType,
            cursor.entity_type.as_str(),
            cursor.id,
            direction,
        ),
        AuditLogSort::EntityName => nullable_after(
            Column::EntityName,
            cursor.entity_name.as_deref(),
            cursor.id,
            direction,
        ),
        AuditLogSort::IpAddress => nullable_after(
            Column::IpAddress,
            cursor.ip_address.as_deref(),
            cursor.id,
            direction,
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use chrono::{Duration, TimeZone, Utc};
    use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend};

    use super::{
        AuditLogFilters, AuditLogOrder, AuditLogSort, audit_log_export_snapshot,
        find_audit_log_export_page,
    };
    use crate::audit_log::{AuditLogCreate, AuditLogEntry, Model, record_audit_logs};
    use crate::sort::SortOrder;

    async fn db() -> DatabaseConnection {
        let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
        db.execute(
            &sea_orm::Schema::new(DbBackend::Sqlite).create_table_from_entity(super::Entity),
        )
        .await
        .unwrap();
        db
    }

    /// 30 rows with ties on every sort key and NULLs in the nullable ones.
    async fn seed(db: &DatabaseConnection) {
        let base = Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0).unwrap();
        let requests = (0..30_i64)
            .map(|index| AuditLogCreate {
                user_id: index % 4,
                action: ["login", "logout", "update"][usize::try_from(index % 3).unwrap()]
                    .to_string(),
                entity_type: if index % 2 == 0 { "user" } else { "team" }.to_string(),
                entity_id: Some(index % 5),
                entity_name: (index % 3 != 0).then(|| format!("name-{}", index % 4)),
                details: None,
                ip_address: (index % 4 != 0).then(|| format!("10.0.0.{}", index % 3)),
                user_agent: None,
                created_at: base + Duration::seconds(index / 3),
                correlation_id: None,
            })
            .collect();
        record_audit_logs(db, requests).await.unwrap();
    }

    fn nullable_cmp(left: Option<&String>, right: Option<&String>, order: SortOrder) -> Ordering {
        match (left, right) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(left), Some(right)) => match order {
                SortOrder::Asc => left.cmp(right),
                SortOrder::Desc => right.cmp(left),
            },
        }
    }

    fn reference(mut rows: Vec<Model>, order: AuditLogOrder) -> Vec<i64> {
        let directed = |ordering: Ordering| match order.order {
            SortOrder::Asc => ordering,
            SortOrder::Desc => ordering.reverse(),
        };
        rows.sort_by(|left, right| {
            let key = match order.sort {
                AuditLogSort::Id => Ordering::Equal,
                AuditLogSort::CreatedAt => directed(left.created_at.cmp(&right.created_at)),
                AuditLogSort::UserId => directed(left.user_id.cmp(&right.user_id)),
                AuditLogSort::Action => directed(left.action.cmp(&right.action)),
                AuditLogSort::EntityType => directed(left.entity_type.cmp(&right.entity_type)),
                AuditLogSort::EntityName => nullable_cmp(
                    left.entity_name.as_ref(),
                    right.entity_name.as_ref(),
                    order.order,
                ),
                AuditLogSort::IpAddress => nullable_cmp(
                    left.ip_address.as_ref(),
                    right.ip_address.as_ref(),
                    order.order,
                ),
            };
            key.then_with(|| directed(left.id.cmp(&right.id)))
        });
        rows.into_iter().map(|row| row.id).collect()
    }

    async fn export_ids(
        db: &DatabaseConnection,
        filters: &AuditLogFilters,
        order: AuditLogOrder,
        page_size: u64,
    ) -> Vec<i64> {
        let Some(snapshot) = audit_log_export_snapshot(db, filters).await.unwrap() else {
            return Vec::new();
        };
        let mut ids = Vec::new();
        let mut cursor: Option<AuditLogEntry> = None;
        loop {
            let page = find_audit_log_export_page(
                db,
                filters,
                order,
                snapshot,
                cursor.as_ref(),
                page_size,
            )
            .await
            .unwrap();
            if page.is_empty() {
                break;
            }
            ids.extend(page.iter().map(|row| row.id));
            cursor = page.last().cloned();
        }
        assert_eq!(u64::try_from(ids.len()).unwrap(), snapshot.total);
        ids
    }

    #[tokio::test]
    async fn every_sort_and_direction_pages_exactly_like_a_full_sort() {
        let db = db().await;
        seed(&db).await;
        let all = <super::Entity as sea_orm::EntityTrait>::find()
            .all(&db)
            .await
            .unwrap();
        for sort in [
            AuditLogSort::Id,
            AuditLogSort::CreatedAt,
            AuditLogSort::UserId,
            AuditLogSort::Action,
            AuditLogSort::EntityType,
            AuditLogSort::EntityName,
            AuditLogSort::IpAddress,
        ] {
            for direction in [SortOrder::Asc, SortOrder::Desc] {
                let order = AuditLogOrder {
                    sort,
                    order: direction,
                };
                let expected = reference(all.clone(), order);
                // Page sizes around the tie groups: 1, a divisor, a non-divisor, all, more.
                for page_size in [1, 3, 4, 30, 31] {
                    assert_eq!(
                        export_ids(&db, &AuditLogFilters::default(), order, page_size).await,
                        expected,
                        "{order:?} page {page_size}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn snapshot_excludes_rows_written_during_the_export() {
        let db = db().await;
        seed(&db).await;
        let filters = AuditLogFilters::default();
        let snapshot = audit_log_export_snapshot(&db, &filters)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snapshot.total, 30);
        let order = AuditLogOrder::default();
        let first = find_audit_log_export_page(&db, &filters, order, snapshot, None, 10)
            .await
            .unwrap();
        // A newer row arrives mid-export.
        record_audit_logs(
            &db,
            vec![AuditLogCreate {
                user_id: 1,
                action: "login".to_string(),
                entity_type: "user".to_string(),
                entity_id: None,
                entity_name: None,
                details: None,
                ip_address: None,
                user_agent: None,
                created_at: Utc::now(),
                correlation_id: None,
            }],
        )
        .await
        .unwrap();
        let rest = find_audit_log_export_page(&db, &filters, order, snapshot, first.last(), 100)
            .await
            .unwrap();
        assert_eq!(first.len() + rest.len(), 30);
        assert!(rest.iter().all(|row| row.id <= snapshot.max_id));
    }

    #[tokio::test]
    async fn filters_apply_to_snapshot_and_pages_and_empty_is_none() {
        let db = db().await;
        assert_eq!(
            audit_log_export_snapshot(&db, &AuditLogFilters::default())
                .await
                .unwrap(),
            None
        );
        seed(&db).await;
        let filters = AuditLogFilters {
            user_id: Some(1),
            entity_type: Some("team".to_string()),
            ..AuditLogFilters::default()
        };
        let ids = export_ids(&db, &filters, AuditLogOrder::default(), 2).await;
        let all = <super::Entity as sea_orm::EntityTrait>::find()
            .all(&db)
            .await
            .unwrap();
        let expected: Vec<_> = reference(
            all.into_iter()
                .filter(|row| row.user_id == 1 && row.entity_type == "team")
                .collect(),
            AuditLogOrder::default(),
        );
        assert_ne!(expected, Vec::<i64>::new());
        assert_eq!(ids, expected);
        let none = AuditLogFilters {
            action: Some("missing".to_string()),
            ..AuditLogFilters::default()
        };
        assert_eq!(audit_log_export_snapshot(&db, &none).await.unwrap(), None);
    }
}
