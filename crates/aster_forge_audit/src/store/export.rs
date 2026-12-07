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
//! The pages are the keyset query of [`super::order`], bounded by the snapshot's id.

use sea_orm::{
    ColumnTrait, Condition, EntityTrait, ExprTrait, PaginatorTrait, QueryFilter, QuerySelect,
    sea_query::Expr,
};

use super::entity::{Column, Entity};
use super::order::{AuditLogCursor, keyset};
use super::{
    AuditLogEntry, AuditLogFilter, AuditLogOrder, AuditLogStore, AuditLogStoreError, Result,
    database,
};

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
    /// The position of the last row returned, which the next page continues after.
    cursor: Option<AuditLogCursor>,
}

impl ExportScan {
    /// Matching rows at the snapshot.
    pub(crate) const fn total(&self) -> u64 {
        self.total
    }

    /// Moves the export past `last`, the last row of a page it handed out.
    pub(crate) fn advance(&mut self, last: &AuditLogEntry) {
        self.cursor = Some(AuditLogCursor::at(self.order, last));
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
        let condition = scan.condition.clone().add(Column::Id.lte(max_id));
        let rows = keyset(condition, scan.order, scan.cursor.as_ref())
            .limit(limit)
            .all(&self.db)
            .await
            .map_err(database)?;
        Ok(rows.into_iter().map(AuditLogEntry::from).collect())
    }
}
