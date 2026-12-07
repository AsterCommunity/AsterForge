//! The read side of an export: a snapshot of what matches, then keyset pages in a total order.
//!
//! An export first reads, in one read snapshot, the largest matching id and the number of
//! matching rows. Every page is bounded by that id and continues strictly after the previous
//! page's last row (keyset pagination, never `OFFSET`), so each page costs one bounded query and
//! the export holds no more than one page however many rows match. Each page runs on its own
//! pooled connection: no transaction stays open while the product streams the response to a
//! client at the client's pace.
//!
//! The pages therefore read the rows as committed when each page runs, bounded by the snapshot's
//! id. Two concurrent changes make the streamed rows differ from the snapshot's total:
//!
//! - a row whose id was allocated before the snapshot but whose transaction committed after it
//!   (ids are allocated at insert, not at commit) is streamed, although the total missed it, only
//!   when it sorts after the last row already streamed; a row that sorts before it is not;
//! - a row deleted after the snapshot (retention purging it) is not streamed.
//!
//! Neither loses a row that stayed committed: every row matching the filters with an id up to
//! the bound, committed before the snapshot and not deleted, is streamed exactly once. Holding
//! one read snapshot across the pages would make the total exact, but a slow or stalled client
//! would then hold a pool connection (on `SQLite`, where the writer pool has one connection, every
//! write of the product) and the database's oldest snapshot for as long as the download lasts.
//!
//! Ordering is total: the sort key, then `id` in the same direction. The nullable keys sort
//! `NULL` last in both directions.

use aster_forge_db::sort::{SortOrder, order_by_column_with_id, order_by_id};
use sea_orm::{
    ColumnTrait, Condition, EntityTrait, ExprTrait, PaginatorTrait, QueryFilter, QueryOrder,
    QuerySelect, Select, sea_query::Expr,
};

use super::entity::{Column, Entity};
use super::{AuditLogEntry, AuditLogFilter, AuditLogStore, AuditLogStoreError, Result, database};

/// The column an audit log export is sorted by; ties are broken by `id` in the same direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditLogSortKey {
    /// The row id alone.
    Id,
    /// The creation time.
    CreatedAt,
    /// The actor user id.
    UserId,
    /// The action wire value.
    Action,
    /// The entity type wire value.
    EntityType,
    /// The entity display name; rows without one come last in both directions.
    EntityName,
    /// The client IP; rows without one come last in both directions.
    IpAddress,
}

/// The order of an audit log export: a sort key and its direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditLogOrder {
    /// The sort key.
    pub key: AuditLogSortKey,
    /// The direction of the key and of the `id` tiebreaker.
    pub direction: SortOrder,
}

impl Default for AuditLogOrder {
    /// Newest first, the order of [`AuditLogStore::find_with_filters_cursor`].
    fn default() -> Self {
        Self {
            key: AuditLogSortKey::CreatedAt,
            direction: SortOrder::Desc,
        }
    }
}

/// One export's position: the snapshot it is bounded by and the last row it returned.
#[derive(Debug)]
pub(crate) struct ExportScan {
    /// The export's filters, owning their values.
    condition: Condition,
    order: AuditLogOrder,
    /// The largest matching id at the snapshot; `None` when nothing matched.
    max_id: Option<i64>,
    /// Matching rows at the snapshot.
    total: u64,
    /// The last row returned, which the next page continues after.
    cursor: Option<AuditLogEntry>,
}

impl ExportScan {
    /// Matching rows at the snapshot.
    pub(crate) const fn total(&self) -> u64 {
        self.total
    }

    /// Moves the export past `last`, the last row of a page it handed out.
    pub(crate) fn advance(&mut self, last: AuditLogEntry) {
        self.cursor = Some(last);
    }
}

impl AuditLogStore {
    /// Reads the snapshot an export is bounded by: the largest matching id and the number of
    /// matching rows, in one read snapshot so the two agree.
    pub(crate) async fn begin_export_scan(
        &self,
        filter: &AuditLogFilter<'_>,
        order: AuditLogOrder,
    ) -> Result<ExportScan> {
        let condition = filter.condition();
        let max_id = Entity::find()
            .filter(condition.clone())
            .select_only()
            .column_as(Expr::col(Column::Id).max(), "max_id");
        let count = Entity::find().filter(condition.clone());
        let (max_id, total) =
            aster_forge_db::transaction::with_read_snapshot(&self.db, async |snapshot| {
                let max_id = max_id
                    .into_tuple::<Option<i64>>()
                    .one(snapshot)
                    .await
                    .map_err(database)?
                    .flatten();
                // Test hook: a row committed here is in neither the bound nor the total.
                aster_forge_db::pause_point!("audit_log_export.after_max_id");
                let total = count.count(snapshot).await.map_err(database)?;
                Ok::<_, AuditLogStoreError>((max_id, total))
            })
            .await?;
        Ok(ExportScan {
            condition,
            order,
            max_id,
            total,
            cursor: None,
        })
    }

    /// The next page of an export: at most `limit` rows strictly after the last row the export
    /// handed out, in export order. An empty page ends the export.
    ///
    /// Reading a page does not move the export: the caller calls [`ExportScan::advance`] once it
    /// has handed the page out, so a read cancelled or failed before that reads the same page
    /// again.
    pub(crate) async fn next_export_page(
        &self,
        scan: &ExportScan,
        limit: u64,
    ) -> Result<Vec<AuditLogEntry>> {
        let Some(max_id) = scan.max_id else {
            return Ok(Vec::new());
        };
        let mut page = Entity::find()
            .filter(scan.condition.clone())
            .filter(Column::Id.lte(max_id));
        if let Some(cursor) = &scan.cursor {
            page = page.filter(after(cursor, scan.order));
        }
        let rows = ordered(page, scan.order)
            .limit(limit)
            .all(&self.db)
            .await
            .map_err(database)?;
        Ok(rows.into_iter().map(AuditLogEntry::from).collect())
    }
}

/// `query` in export order: the key (nullable keys `NULL` last), then `id`, in one direction.
fn ordered(mut query: Select<Entity>, order: AuditLogOrder) -> Select<Entity> {
    let column = match order.key {
        AuditLogSortKey::Id => return order_by_id(query, Column::Id, order.direction),
        AuditLogSortKey::CreatedAt => Column::CreatedAt,
        AuditLogSortKey::UserId => Column::UserId,
        AuditLogSortKey::Action => Column::Action,
        AuditLogSortKey::EntityType => Column::EntityType,
        AuditLogSortKey::EntityName => {
            query = query.order_by_asc(Column::EntityName.is_null());
            Column::EntityName
        }
        AuditLogSortKey::IpAddress => {
            query = query.order_by_asc(Column::IpAddress.is_null());
            Column::IpAddress
        }
    };
    order_by_column_with_id(query, column, order.direction, Column::Id)
}

/// The rows strictly after `cursor` in export order.
fn after(cursor: &AuditLogEntry, order: AuditLogOrder) -> Condition {
    let direction = order.direction;
    match order.key {
        AuditLogSortKey::Id => id_after(cursor.id, direction),
        AuditLogSortKey::CreatedAt => {
            value_after(Column::CreatedAt, cursor.created_at, cursor.id, direction)
        }
        AuditLogSortKey::UserId => {
            value_after(Column::UserId, cursor.user_id, cursor.id, direction)
        }
        AuditLogSortKey::Action => {
            value_after(Column::Action, cursor.action.as_str(), cursor.id, direction)
        }
        AuditLogSortKey::EntityType => value_after(
            Column::EntityType,
            cursor.entity_type.as_str(),
            cursor.id,
            direction,
        ),
        AuditLogSortKey::EntityName => nullable_after(
            Column::EntityName,
            cursor.entity_name.as_deref(),
            cursor.id,
            direction,
        ),
        AuditLogSortKey::IpAddress => nullable_after(
            Column::IpAddress,
            cursor.ip_address.as_deref(),
            cursor.id,
            direction,
        ),
    }
}

fn id_after(id: i64, direction: SortOrder) -> Condition {
    Condition::all().add(match direction {
        SortOrder::Asc => Column::Id.gt(id),
        SortOrder::Desc => Column::Id.lt(id),
    })
}

/// After `(value, id)` on a non-null key.
fn value_after<V>(column: Column, value: V, id: i64, direction: SortOrder) -> Condition
where
    V: Clone + Into<sea_orm::Value>,
{
    let beyond = match direction {
        SortOrder::Asc => column.gt(value.clone()),
        SortOrder::Desc => column.lt(value.clone()),
    };
    Condition::any().add(beyond).add(
        Condition::all()
            .add(column.eq(value))
            .add(id_after(id, direction)),
    )
}

/// After `(value, id)` on a nullable key whose `NULL`s come last.
fn nullable_after(column: Column, value: Option<&str>, id: i64, direction: SortOrder) -> Condition {
    let Some(value) = value else {
        // Among the trailing NULLs: only the later ids remain.
        return Condition::all()
            .add(column.is_null())
            .add(id_after(id, direction));
    };
    let beyond = match direction {
        SortOrder::Asc => column.gt(value),
        SortOrder::Desc => column.lt(value),
    };
    Condition::any().add(column.is_null()).add(beyond).add(
        Condition::all()
            .add(column.eq(value))
            .add(id_after(id, direction)),
    )
}
