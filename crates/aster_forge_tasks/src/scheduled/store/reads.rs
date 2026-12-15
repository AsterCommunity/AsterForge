//! What an operator reads about a namespace's scheduled tasks: each task's run status
//! ([`ScheduledTaskDbStore::statuses`]) and the events of their runs
//! ([`ScheduledTaskDbStore::events`]).

use std::num::{NonZeroU32, NonZeroU64};

use aster_forge_api::{CursorPage, IdCursor};
use aster_forge_db::DbError;
use aster_forge_db::transaction::with_read_snapshot;
use aster_forge_utils::reverse_dns::ReverseDns;
use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait as _, EntityTrait as _, PaginatorTrait as _, QueryFilter as _, QueryOrder as _,
    QuerySelect as _,
};

use super::complete::stored_state;
use super::entity::{self, event};
use super::{Result, ScheduledTaskDbStore, ScheduledTaskStoreError};
use crate::{ScheduledRunEvent, ScheduledRunState};

/// The stored name of a `worked` event.
const WORKED: &str = "worked";
/// The stored name of a degraded failure: a `degraded` event, and the status's severity.
pub(super) const DEGRADED: &str = "degraded";
/// The stored name of a failure: a `failed` event, and the status's severity.
pub(super) const FAILED: &str = "failed";
/// The stored name of a `recovered` event.
const RECOVERED: &str = "recovered";

/// The `event` column's value for `event`.
pub(super) const fn stored_name(event: &ScheduledRunEvent) -> &'static str {
    match event {
        ScheduledRunEvent::Worked { .. } => WORKED,
        ScheduledRunEvent::Degraded { .. } => DEGRADED,
        ScheduledRunEvent::Failed { .. } => FAILED,
        ScheduledRunEvent::Recovered { .. } => RECOVERED,
    }
}

/// The ceiling on one [`ScheduledTaskDbStore::events`] page, an overflow guard: a larger `limit`
/// is cut to it.
const EVENT_PAGE_CEILING: NonZeroU64 = match NonZeroU64::new(1_000) {
    Some(ceiling) => ceiling,
    None => NonZeroU64::MIN,
};

/// One scheduled task's run status, for an operator ([`ScheduledTaskDbStore::statuses`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduledTaskStatus {
    /// The task's name.
    pub name: String,
    /// The operator-facing name its runner registered.
    pub display_name: String,
    /// Whether it is failing, and when a run last did work.
    pub state: ScheduledRunState,
    /// When its last run finished; `None` before the first.
    pub last_run_at: Option<DateTime<Utc>>,
    /// What the last run that did work did.
    pub last_summary: Option<String>,
    /// The last failure's stable code, while failing (its severity is in `state`).
    pub last_error_code: Option<String>,
    /// The last failure's operator text, while failing.
    pub last_error: Option<String>,
    /// When it is next due.
    pub next_run_at: DateTime<Utc>,
}

/// One event of a scheduled task's runs ([`ScheduledTaskDbStore::events`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduledTaskEvent {
    /// The event id; events are listed newest first.
    pub id: i64,
    /// The task's name.
    pub task_name: String,
    /// What happened.
    pub kind: ScheduledRunEvent,
    /// When the run started.
    pub started_at: DateTime<Utc>,
    /// When the run finished.
    pub finished_at: DateTime<Utc>,
}

impl ScheduledTaskDbStore {
    /// The run status of every scheduled task of `namespace` the catalog holds, by name. The
    /// catalog keeps the row of a task the product no longer registers: the product filters or
    /// marks those by its current task names.
    ///
    /// # Errors
    ///
    /// [`ScheduledTaskStoreError::Database`].
    pub async fn statuses(&self, namespace: &ReverseDns) -> Result<Vec<ScheduledTaskStatus>> {
        let rows = entity::Entity::find()
            .filter(entity::Column::Namespace.eq(namespace.as_str()))
            .order_by_asc(entity::Column::TaskName)
            .all(&self.db)
            .await
            .map_err(DbError::from)?;
        Ok(rows
            .into_iter()
            .map(|row| ScheduledTaskStatus {
                state: stored_state(&row),
                name: row.task_name,
                display_name: row.display_name,
                last_run_at: row.last_finished_at,
                last_summary: row.last_summary,
                last_error_code: row.last_error_code,
                last_error: row.last_error,
                next_run_at: row.next_run_at,
            })
            .collect())
    }

    /// Up to `limit` events of `namespace`'s scheduled tasks (at least one; at most 1,000),
    /// newest first, after `cursor` when it is set, with how many there are in all, read in one
    /// snapshot. A row whose event is not one this store writes is not listed or counted.
    ///
    /// Pages run by id. On `PostgreSQL` ids are taken at insert and commits may land out of
    /// order, so an event that took a lower id but committed after a page was read can be
    /// missed by that paging (a later read from the start shows it): this is an operator's
    /// history, not a queue to consume.
    ///
    /// # Errors
    ///
    /// [`ScheduledTaskStoreError::Database`].
    pub async fn events(
        &self,
        namespace: &ReverseDns,
        limit: u64,
        cursor: Option<&IdCursor>,
    ) -> Result<CursorPage<ScheduledTaskEvent, IdCursor>> {
        let limit = NonZeroU64::new(limit)
            .unwrap_or(NonZeroU64::MIN)
            .min(EVENT_PAGE_CEILING);
        let all = event::Entity::find()
            .filter(event::Column::Namespace.eq(namespace.as_str()))
            .filter(event::Column::Event.is_in([WORKED, DEGRADED, FAILED, RECOVERED]));
        let mut page = all.clone();
        if let Some(cursor) = cursor {
            page = page.filter(event::Column::Id.lt(cursor.id));
        }
        let page = page
            .order_by_desc(event::Column::Id)
            .limit(limit.get().saturating_add(1));
        let (total, rows) = with_read_snapshot(&self.db, async |snapshot| {
            let total = all.count(snapshot).await.map_err(DbError::from)?;
            let rows = page.all(snapshot).await.map_err(DbError::from)?;
            Ok::<_, ScheduledTaskStoreError>((total, rows))
        })
        .await?;
        let items = rows.into_iter().filter_map(event_of).collect();
        Ok(CursorPage::from_overfetch(items, total, limit, |last| {
            IdCursor { id: last.id }
        }))
    }
}

/// The event `row` records. The optional columns read as empty text when missing (written
/// outside the store); a row of another event was filtered out by the query.
fn event_of(row: event::Model) -> Option<ScheduledTaskEvent> {
    let kind = match row.event.as_str() {
        WORKED => ScheduledRunEvent::Worked {
            summary: row.summary.unwrap_or_default(),
        },
        DEGRADED => ScheduledRunEvent::Degraded {
            code: row.error_code.unwrap_or_default(),
            text: row.error.unwrap_or_default(),
        },
        FAILED => ScheduledRunEvent::Failed {
            code: row.error_code.unwrap_or_default(),
            text: row.error.unwrap_or_default(),
        },
        RECOVERED => ScheduledRunEvent::Recovered {
            failures: row
                .failures
                .and_then(|failures| u32::try_from(failures).ok())
                .and_then(NonZeroU32::new)
                .unwrap_or(NonZeroU32::MIN),
        },
        _ => return None,
    };
    Some(ScheduledTaskEvent {
        id: row.id,
        task_name: row.task_name,
        kind,
        started_at: row.started_at,
        finished_at: row.finished_at,
    })
}
