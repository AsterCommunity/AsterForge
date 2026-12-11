//! The candidate walk without the SQL condition: a row that does not decode is quarantined and the
//! walk goes on; rows passed over stop it after `MAX_PASSED_OVER`, counted row by row.

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::transaction::with_transaction;
use sea_orm::{ColumnTrait as _, Condition};

use super::quarantine::corrupt_past_the_condition;
use super::*;
use crate::queue::store::TaskStoreError;
use crate::queue::store::entity::task::Column;
use crate::queue::store::walk::{Candidates, MAX_PASSED_OVER};

pub(super) async fn contract(backend: Backend) {
    a_bad_row_is_quarantined_and_the_walk_goes_on(backend).await;
    the_walk_passes_over_at_most_its_bound(backend).await;
    a_row_flagged_after_the_page_is_skipped(backend).await;
}

/// The ids the walk over the namespace's tasks returns (no `decodable` condition), each passed
/// over as if refused, and the ids it quarantined.
async fn walk(tasks: &Tasks) -> (Vec<i64>, Vec<i64>) {
    with_transaction(&tasks.db, async |txn| {
        let mut candidates = Candidates::new(
            Condition::all().add(Column::Namespace.eq(NAMESPACE.as_str())),
            Column::NextRunAt,
            at(5),
        );
        let mut ids = Vec::new();
        while let Some(task) = candidates.next(txn, 1).await? {
            ids.push(task.row.id);
            candidates.pass_over();
        }
        Ok::<_, TaskStoreError>((ids, candidates.into_quarantined()))
    })
    .await
    .expect("walk")
}

/// The oldest rows do not decode, one by a value the lifecycle refuses and one by a value the
/// driver cannot read: the walk quarantines both (spending none of its pass-over budget) and
/// returns the healthy rows behind them, in order. A second walk does not meet them.
async fn a_bad_row_is_quarantined_and_the_walk_goes_on(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let refused = tasks.enqueue(at(0), task("render")).await;
    let unreadable = tasks.enqueue(at(0), task("render")).await;
    let first = tasks.enqueue(at(1), task("render")).await;
    let second = tasks.enqueue(at(2), task("render")).await;
    tasks
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_tasks SET attempt_count = -1 WHERE id = {}",
            refused.row.id
        ))
        .await
        .expect("corrupt");
    corrupt_past_the_condition(&tasks, unreadable.row.id).await;
    let (ids, quarantined) = walk(&tasks).await;
    assert_eq!(ids, [first.row.id, second.row.id]);
    assert_eq!(quarantined, [refused.row.id, unreadable.row.id]);
    for id in [refused.row.id, unreadable.row.id] {
        assert!(tasks.quarantined(id).await, "{id}");
    }
    let (ids, quarantined) = walk(&tasks).await;
    assert_eq!(ids, [first.row.id, second.row.id]);
    assert_eq!(quarantined, Vec::<i64>::new());
    tasks.close().await;
}

/// More candidates than the walk passes over, each passed over by its caller: it returns exactly
/// the first `MAX_PASSED_OVER`, in order and each once (the keyset advances row by row), and stops.
async fn the_walk_passes_over_at_most_its_bound(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let mut queued = Vec::new();
    for _ in 0..300 {
        queued.push(tasks.enqueue(at(0), task("render")).await.row.id);
    }
    let (ids, quarantined) = walk(&tasks).await;
    assert_eq!(ids, queued.get(..MAX_PASSED_OVER).expect("enough rows"));
    assert_eq!(quarantined, Vec::<i64>::new());
    tasks.close().await;
}

/// A row quarantined after the walk read its page (here by the walk's own transaction): the
/// locking read re-checks the flag, so the walk neither returns it (claimed while flagged) nor
/// quarantines it again, and goes on to the next row.
async fn a_row_flagged_after_the_page_is_skipped(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let first = tasks.enqueue(at(0), task("render")).await;
    let flagged = tasks.enqueue(at(1), task("render")).await;
    let third = tasks.enqueue(at(2), task("render")).await;
    let (ids, quarantined) = with_transaction(&tasks.db, async |txn| {
        let mut candidates = Candidates::new(
            Condition::all().add(Column::Namespace.eq(NAMESPACE.as_str())),
            Column::NextRunAt,
            at(5),
        );
        let mut ids = Vec::new();
        while let Some(task) = candidates.next(txn, 1).await? {
            ids.push(task.row.id);
            if task.row.id == first.row.id {
                txn.execute_sql(&format!(
                    "UPDATE aster_forge_tasks SET quarantined_at = updated_at WHERE id = {}",
                    flagged.row.id
                ))
                .await
                .expect("flag");
            }
            candidates.pass_over();
        }
        Ok::<_, TaskStoreError>((ids, candidates.into_quarantined()))
    })
    .await
    .expect("walk");
    assert_eq!(ids, [first.row.id, third.row.id]);
    assert_eq!(quarantined, Vec::<i64>::new());
    tasks.close().await;
}
