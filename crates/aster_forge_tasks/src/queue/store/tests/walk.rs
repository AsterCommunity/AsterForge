//! The candidate walk without the SQL condition: rows the driver cannot read are passed over and
//! counted, the walk goes on, and it stops after `MAX_PASSED_OVER` of them.

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: `DatabaseBackend` is `#[non_exhaustive]`, and a backend not named holds no unreadable value"
)]

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::transaction::with_transaction;
use sea_orm::{ColumnTrait as _, Condition, DatabaseBackend};

use super::executor::lane;
use super::*;
use crate::queue::store::TaskStoreError;
use crate::queue::store::entity::task::Column;
use crate::queue::store::query::TaskListFilter;
use crate::queue::store::row::UndecodableTask;
use crate::queue::store::walk::{Candidates, MAX_PASSED_OVER};

pub(super) async fn contract(backend: Backend) {
    unreadable_rows_are_passed_over_without_the_condition(backend).await;
    the_walk_stops_after_passing_over_its_bound(backend).await;
}

/// A value the driver cannot read into the column's type, on backends that can hold one: an
/// `int` past `i32::MAX` (`SQLite` stores any integer), `-infinity` (`PostgreSQL`). `MySQL`'s
/// columns hold only readable values.
fn unreadable(backend: DatabaseBackend) -> Option<&'static str> {
    match backend {
        DatabaseBackend::Sqlite => Some("attempt_count = 2147483648"),
        DatabaseBackend::Postgres => Some("next_run_at = '-infinity'"),
        _ => None,
    }
}

/// The ids the walk over the namespace's tasks returns (no `decodable` condition), with the
/// rows it passed over as undecodable.
async fn walk(tasks: &Tasks) -> (Vec<i64>, Vec<UndecodableTask>) {
    with_transaction(&tasks.db, async |txn| {
        let mut candidates = Candidates::new(
            Condition::all().add(Column::Namespace.eq(NAMESPACE.as_str())),
            Column::NextRunAt,
        );
        let mut ids = Vec::new();
        while let Some(task) = candidates.next(txn, 1).await? {
            ids.push(task.row.id);
            candidates.pass_over();
        }
        Ok::<_, TaskStoreError>((ids, candidates.undecodable().to_vec()))
    })
    .await
    .expect("walk")
}

/// The oldest row does not read at all: the walk passes over it, counts it, and returns the
/// healthy rows behind it, in order.
async fn unreadable_rows_are_passed_over_without_the_condition(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let Some(change) = unreadable(tasks.db.get_database_backend()) else {
        tasks.close().await;
        return;
    };
    let broken = tasks.enqueue(at(0), task("render")).await;
    let first = tasks.enqueue(at(1), task("render")).await;
    let second = tasks.enqueue(at(2), task("render")).await;
    tasks
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_tasks SET {change} WHERE id = {}",
            broken.row.id
        ))
        .await
        .expect("unreadable");
    let (ids, undecodable) = walk(&tasks).await;
    assert_eq!(ids, [first.row.id, second.row.id]);
    assert_eq!(undecodable, [UndecodableTask::unreadable(broken.row.id)]);
    // The store's reads tell it apart too: a read of it alone is `CorruptRow`, a listing reports
    // it and lists the rest, and the lane goes on.
    let error = tasks
        .store
        .find(&NAMESPACE, broken.row.id)
        .await
        .expect_err("unreadable");
    assert!(
        matches!(error, TaskStoreError::CorruptRow { id, column: None } if id == broken.row.id),
        "{error:?}"
    );
    let listing = tasks
        .store
        .list(&NAMESPACE, &TaskListFilter::default(), None, 10)
        .await
        .expect("a page with an unreadable task still lists");
    assert_eq!(
        listing
            .tasks
            .iter()
            .map(|task| task.row.id)
            .collect::<Vec<_>>(),
        [second.row.id, first.row.id]
    );
    assert_eq!(
        listing.undecodable,
        [UndecodableTask::unreadable(broken.row.id)]
    );
    let claimed = tasks
        .at(at(5))
        .claim(&lane(&["render"], 1, None))
        .await
        .expect("claim");
    assert_eq!(
        claimed.iter().map(|task| task.row.id).collect::<Vec<_>>(),
        [first.row.id]
    );
    tasks.close().await;
}

/// More unreadable rows than the walk passes over, ahead of a healthy one: it stops after
/// `MAX_PASSED_OVER` of them, checked before each row, and returns nothing.
async fn the_walk_stops_after_passing_over_its_bound(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let Some(change) = unreadable(tasks.db.get_database_backend()) else {
        tasks.close().await;
        return;
    };
    for _ in 0..300 {
        tasks.enqueue(at(0), task("render")).await;
    }
    tasks
        .db
        .execute_sql(&format!("UPDATE aster_forge_tasks SET {change}"))
        .await
        .expect("unreadable");
    tasks.enqueue(at(1), task("render")).await;
    let (ids, undecodable): (Vec<i64>, Vec<UndecodableTask>) = walk(&tasks).await;
    assert_eq!(ids, Vec::<i64>::new());
    assert_eq!(undecodable.len(), MAX_PASSED_OVER);
    tasks.close().await;
}
