//! Claims: due order, quotas, reclaims, namespaces and kinds.

#![expect(
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test, and each scenario reads top to bottom"
)]

use super::executor::lane;
use super::*;
use crate::queue::store::apply::{Applied, TaskChange};
use crate::queue::store::entity::lane as lane_entity;
use crate::queue::store::query::TaskListFilter;
use crate::{ProcessingToken, TaskPhase};

pub(super) async fn contract(backend: Backend) {
    claims_take_due_tasks_oldest_first(backend).await;
    the_cluster_quota_counts_live_leases(backend).await;
    an_ended_lease_is_reclaimed(backend).await;
    claims_stay_in_their_namespace_and_kinds(backend).await;
    an_idle_poll_writes_nothing(backend).await;
    an_idle_poll_waits_for_no_writer(backend).await;
    undecodable_tasks_ahead_never_starve_the_lane(backend).await;
    exhausted_tokens_ahead_do_not_stop_the_claim(backend).await;
    a_lease_in_the_far_future_holds_no_cluster_slot(backend).await;
    a_quarantined_task_holds_no_cluster_slot(backend).await;
}

/// Only due tasks, the oldest due first, at most the free local workers; the lane's row is
/// created by the first claim.
async fn claims_take_due_tasks_oldest_first(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let third = tasks.enqueue(at(3), task("render")).await;
    let first = tasks.enqueue(at(1), task("render")).await;
    let second = tasks.enqueue(at(2), task("render")).await;
    let none = tasks
        .at(at(0))
        .claim(&lane(&["render"], 5, None))
        .await
        .expect("claim")
        .into_tasks();
    assert!(none.is_empty(), "nothing is due yet: {none:?}");
    let claimed = tasks
        .at(at(10))
        .claim(&lane(&["render"], 2, None))
        .await
        .expect("claim")
        .into_tasks();
    let ids: Vec<i64> = claimed.iter().map(|task| task.row.id).collect();
    assert_eq!(ids, [first.row.id, second.row.id]);
    for task in &claimed {
        assert_eq!(tasks.row(task.row.id).await, task.row);
    }
    let rest = tasks
        .at(at(10))
        .claim(&lane(&["render"], 5, None))
        .await
        .expect("claim")
        .into_tasks();
    assert_eq!(
        rest.iter().map(|task| task.row.id).collect::<Vec<_>>(),
        [third.row.id]
    );
    let empty = tasks
        .at(at(10))
        .claim(&lane(&["render"], 0, None))
        .await
        .expect("claim")
        .into_tasks();
    assert!(empty.is_empty(), "{empty:?}");
    let lanes = lane_entity::Entity::find()
        .all(&tasks.db)
        .await
        .expect("lanes");
    assert_eq!(
        lanes,
        [lane_entity::Model {
            namespace: NAMESPACE.as_str().to_owned(),
            lane: "default".to_owned(),
        }]
    );
    tasks.close().await;
}

/// The cluster quota counts the lane's held tasks with a live lease (any instance), not an
/// ended one, and never more than the local workers are claimed.
async fn the_cluster_quota_counts_live_leases(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    for second in 0..4 {
        tasks.enqueue(at(second), task("render")).await;
    }
    let held = tasks
        .at(at(10))
        .claim(&lane(&["render"], 1, Some(2)))
        .await
        .expect("claim")
        .into_tasks();
    assert_eq!(held.len(), 1, "the local workers bound it");
    let more = tasks
        .at(at(11))
        .claim(&lane(&["render"], 5, Some(2)))
        .await
        .expect("claim")
        .into_tasks();
    assert_eq!(more.len(), 1, "one held, quota two: one more");
    let full = tasks
        .at(at(12))
        .claim(&lane(&["render"], 5, Some(2)))
        .await
        .expect("claim")
        .into_tasks();
    assert!(full.is_empty(), "the quota is full: {full:?}");
    // A held task being canceled still counts.
    let canceled = tasks
        .at(at(12))
        .apply(&NAMESPACE, held[0].row.id, &TaskChange::RequestCancel)
        .await
        .expect("cancel");
    assert!(matches!(canceled, Applied::Written { .. }));
    let still_full = tasks
        .at(at(12))
        .claim(&lane(&["render"], 5, Some(2)))
        .await
        .expect("claim")
        .into_tasks();
    assert!(still_full.is_empty(), "{still_full:?}");
    // Both leases end at 70 and 71: from 71 on, neither counts and both are reclaimable.
    let after = tasks
        .at(at(71))
        .claim(&lane(&["render"], 5, Some(2)))
        .await
        .expect("claim")
        .into_tasks();
    assert_eq!(after.len(), 2, "{after:?}");
    tasks.close().await;
}

/// A task whose lease ended is claimed again with the next token, its phase (a pending
/// cancellation) and attempts kept; one whose lease has not ended is not.
async fn an_ended_lease_is_reclaimed(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queued = tasks.enqueue(at(0), task("render")).await;
    let first = tasks
        .at(at(1))
        .claim(&lane(&["render"], 1, None))
        .await
        .expect("claim")
        .into_tasks();
    assert_eq!(first.len(), 1);
    let leased = tasks
        .at(at(60))
        .claim(&lane(&["render"], 1, None))
        .await
        .expect("claim")
        .into_tasks();
    assert!(leased.is_empty(), "the lease ends at 61: {leased:?}");
    let again = tasks
        .at(at(61))
        .claim(&lane(&["render"], 1, None))
        .await
        .expect("claim")
        .into_tasks();
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].row.id, queued.row.id);
    assert_eq!(again[0].state.token, ProcessingToken::new(2));
    assert_eq!(
        again[0].state.phase,
        TaskPhase::Processing {
            lease_expires_at: at(121)
        }
    );
    assert_eq!(
        again[0].row.started_at,
        Some(at(1)),
        "the first start stays"
    );
    assert_eq!(again[0].row.processing_started_at, Some(at(61)));
    tasks.close().await;
}

/// A claim takes only its namespace's tasks of its kinds, and never a finished task.
async fn claims_stay_in_their_namespace_and_kinds(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let mine = tasks.enqueue(at(0), task("render")).await;
    tasks.enqueue(at(0), task("thumbnail")).await;
    let store = tasks.at(at(0));
    aster_forge_db::transaction::with_transaction(&tasks.db, async |txn| {
        store
            .enqueue_in(txn, &OTHER_NAMESPACE, task("render"))
            .await
    })
    .await
    .expect("enqueue");
    let canceled = tasks.enqueue(at(0), task("render")).await;
    tasks
        .at(at(0))
        .cancel(&NAMESPACE, canceled.row.id)
        .await
        .expect("cancel");
    let claimed = tasks
        .at(at(1))
        .claim(&lane(&["render"], 10, None))
        .await
        .expect("claim")
        .into_tasks();
    assert_eq!(
        claimed.iter().map(|task| task.row.id).collect::<Vec<_>>(),
        [mine.row.id]
    );
    let no_kinds = tasks
        .at(at(1))
        .claim(&lane(&[], 10, None))
        .await
        .expect("claim")
        .into_tasks();
    assert!(no_kinds.is_empty(), "{no_kinds:?}");
    tasks.close().await;
}

/// The first claim of a lane creates its row (on `SQLite` only once a task is due); every later
/// poll only locks it, and an idle poll writes nothing.
async fn an_idle_poll_writes_nothing(backend: Backend) {
    use aster_forge_db::DbQueryKind::{Insert, Select};
    use aster_forge_db::schema::SchemaPreflight;
    use aster_forge_db::testing::statement_log::LoggedStatement::Succeeded;
    use aster_forge_db::testing::statement_log::StatementLog;

    let tasks = Tasks::open(backend).await;
    let log = std::sync::Arc::new(StatementLog::default());
    let handles = (aster_forge_db::DatabaseConfig {
        url: tasks.database.url().into(),
        pool_size: 1,
        retry_count: 0,
    })
    .opener()
    .metrics(log.clone())
    .open()
    .await
    .expect("recorded connection")
    .attach_reader()
    .await
    .expect("attach the reader");
    let clock = ManualClock::new(at(10));
    let ready = SchemaPreflight::new(
        handles.writer(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(clock.clone())),
    )
    .require::<TaskStore>()
    .run()
    .await
    .expect("preflight");
    let store = TaskStore::connect(&ready, instance()).expect("store");
    log.clear();
    let first = store
        .claim(&lane(&["render"], 1, None))
        .await
        .expect("claim")
        .into_tasks();
    assert!(first.is_empty(), "{first:?}");
    assert_eq!(
        log.take().contains(&Succeeded(Insert)),
        !matches!(backend, Backend::Sqlite),
        "the first claim creates the lane, on SQLite only once a task is due"
    );
    for poll in 0..2 {
        let idle = store
            .claim(&lane(&["render"], 1, None))
            .await
            .expect("claim")
            .into_tasks();
        assert!(idle.is_empty(), "{idle:?}");
        let statements = log.take();
        assert!(
            statements
                .iter()
                .all(|statement| *statement == Succeeded(Select)),
            "poll {poll}: {statements:?}"
        );
    }
    drop(handles);
    tasks.close().await;
}

/// On `SQLite`, an idle poll of a lane and of the cancellations takes no writer lock (#809): while
/// another connection holds it (`BEGIN IMMEDIATE`), both polls answer nothing at once instead of
/// waiting for it. A task that is due is still claimed once the writer is gone.
async fn an_idle_poll_waits_for_no_writer(backend: Backend) {
    use aster_forge_db::ExecuteSql as _;
    use sea_orm::{ConnectOptions, Database};

    if !matches!(backend, Backend::Sqlite) {
        return;
    }
    let tasks = Tasks::open(backend).await;
    let created = tasks
        .at(at(0))
        .claim(&lane(&["render"], 1, None))
        .await
        .expect("claim")
        .into_tasks();
    assert!(created.is_empty(), "{created:?}");
    tasks.enqueue(at(0), task("render")).await;
    let mut options = ConnectOptions::new(tasks.database.url());
    options.max_connections(1).min_connections(1);
    let holder = Database::connect(options).await.expect("second connection");
    holder
        .execute_sql("BEGIN IMMEDIATE")
        .await
        .expect("the writer lock");
    let wait = std::time::Duration::from_secs(3);
    let idle = tokio::time::timeout(wait, tasks.at(at(0)).claim(&lane(&["other"], 1, None)))
        .await
        .expect("the lane's poll waits for no writer")
        .expect("claim");
    assert!(idle.is_empty(), "{idle:?}");
    let cancellations = tokio::time::timeout(
        wait,
        tasks
            .store
            .claim_cancellations(&NAMESPACE, &["render"], 1, crate::LeaseTtl::secs::<60>()),
    )
    .await
    .expect("the cancellations' poll waits for no writer")
    .expect("claim cancellations");
    assert!(cancellations.is_empty(), "{cancellations:?}");
    holder.execute_sql("ROLLBACK").await.expect("release");
    holder.close().await.expect("close");
    let due = tasks
        .at(at(1))
        .claim(&lane(&["render"], 1, None))
        .await
        .expect("claim")
        .into_tasks();
    assert_eq!(due.len(), 1, "{due:?}");
    tasks.close().await;
}

/// Undecodable due tasks (a negative attempt count), more than a claim passes over (300), all
/// ahead of a healthy one: the claim quarantines them and still takes the healthy task; the
/// purge's count reports exactly them, and a listing works as well.
async fn undecodable_tasks_ahead_never_starve_the_lane(backend: Backend) {
    const UNDECODABLE: usize = 300;
    let tasks = Tasks::open(backend).await;
    let template = tasks.enqueue(at(0), task("render")).await.row;
    let mut corrupt = template.clone();
    corrupt.attempt_count = -1;
    tasks.insert_copies(&corrupt, UNDECODABLE).await;
    let healthy = tasks.enqueue(at(1), task("render")).await;
    let claimed = tasks
        .at(at(5))
        .claim(&lane(&["render"], 2, Some(2)))
        .await
        .expect("claim")
        .into_tasks();
    assert_eq!(
        claimed.iter().map(|task| task.row.id).collect::<Vec<_>>(),
        [template.id, healthy.row.id]
    );
    let purged = tasks
        .at(at(5))
        .purge_finished(&NAMESPACE, EVERY_TASK, std::time::Duration::ZERO, 10)
        .await
        .expect("purge");
    assert_eq!(purged, 0);
    tasks.store.reconcile(&NAMESPACE).await.expect("reconcile");
    assert_eq!(
        tasks.quarantined_count(&NAMESPACE),
        u64::try_from(UNDECODABLE).expect("count"),
        "the reconcile's count reports exactly the quarantined tasks"
    );
    let page = tasks
        .store
        .list(&NAMESPACE, &TaskListFilter::default(), None, page(5))
        .await
        .expect("list");
    assert_eq!(page.tasks().len() + page.undecodable().len(), 5);
    tasks.close().await;
}

/// Queued tasks whose token is exhausted (no claim could follow), more than a claim passes over
/// (300), ahead of a healthy one: they do not decode, so the claim quarantines them and reaches the
/// healthy task.
async fn exhausted_tokens_ahead_do_not_stop_the_claim(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let mut exhausted = tasks.enqueue(at(0), task("render")).await.row;
    exhausted.processing_token = i64::MAX;
    let ids = tasks.insert_copies(&exhausted, 300).await;
    let healthy = tasks.enqueue(at(1), task("render")).await;
    let claimed = tasks
        .at(at(5))
        .claim(&lane(&["render"], 1, None))
        .await
        .expect("claim")
        .into_tasks();
    assert_eq!(
        claimed.iter().map(|task| task.row.id).collect::<Vec<_>>(),
        [exhausted.id]
    );
    let claimed = tasks
        .at(at(6))
        .claim(&lane(&["render"], 1, None))
        .await
        .expect("claim")
        .into_tasks();
    assert_eq!(
        claimed.iter().map(|task| task.row.id).collect::<Vec<_>>(),
        [healthy.row.id]
    );
    for id in [ids.first(), ids.last()].into_iter().flatten() {
        assert!(tasks.quarantined(*id).await, "{id}");
    }
    tasks.close().await;
}

/// A held task whose lease ends past the longest lease (a day; here a 2099 sentinel written
/// outside the store) holds no slot
/// of a cluster quota of one: the claim quarantines it and takes the healthy task.
async fn a_lease_in_the_far_future_holds_no_cluster_slot(backend: Backend) {
    use crate::queue::store::entity::task::{Column, Entity};
    use chrono::TimeZone as _;
    use sea_orm::sea_query::Expr;
    use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _};

    let tasks = Tasks::open(backend).await;
    let stuck = tasks.enqueue(at(0), task("render")).await;
    let healthy = tasks.enqueue(at(1), task("render")).await;
    // A sentinel lease a product might write: decades out, though not past `chrono`'s range.
    let far = Utc
        .with_ymd_and_hms(2_099, 12, 31, 0, 0, 0)
        .single()
        .expect("time");
    #[expect(
        clippy::disallowed_methods,
        reason = "test code: writes a row the store never would"
    )]
    let update = Entity::update_many();
    update
        .col_expr(Column::Status, Expr::value("processing"))
        .col_expr(Column::LeaseExpiresAt, Expr::value(Some(far)))
        .filter(Column::Id.eq(stuck.row.id))
        .exec(&tasks.db)
        .await
        .expect("a lease in the far future");
    let claimed = tasks
        .at(at(5))
        .claim(&lane(&["render"], 1, Some(1)))
        .await
        .expect("claim")
        .into_tasks();
    assert_eq!(
        claimed.iter().map(|task| task.row.id).collect::<Vec<_>>(),
        [healthy.row.id]
    );
    assert!(tasks.quarantined(stuck.row.id).await);
    tasks.close().await;
}

/// A held task with a live lease that is quarantined (its row set aside) holds no slot of a
/// cluster quota of one: the next due task is claimed.
async fn a_quarantined_task_holds_no_cluster_slot(backend: Backend) {
    use aster_forge_db::ExecuteSql as _;

    let tasks = Tasks::open(backend).await;
    tasks.enqueue(at(0), task("render")).await;
    let held = tasks
        .at(at(1))
        .claim(&lane(&["render"], 1, Some(1)))
        .await
        .expect("claim")
        .into_tasks();
    let held = held.first().expect("held").row.id;
    tasks
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_tasks SET quarantined_at = updated_at WHERE id = {held}"
        ))
        .await
        .expect("quarantine");
    let next = tasks.enqueue(at(2), task("render")).await;
    let claimed = tasks
        .at(at(3))
        .claim(&lane(&["render"], 1, Some(1)))
        .await
        .expect("claim")
        .into_tasks();
    assert_eq!(
        claimed.iter().map(|task| task.row.id).collect::<Vec<_>>(),
        [next.row.id],
        "the quarantined task's live lease counts for nothing"
    );
    tasks.close().await;
}
