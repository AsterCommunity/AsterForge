//! The test-support read `find` (feature `test-support`): a catalogued task's state through every
//! step a runtime takes.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use aster_forge_api::PageLimit;
use aster_forge_tasks::ScheduledTaskSnapshot;

use super::*;

/// `find` returns the row as each step left it: nothing before the first ensure, the catalog
/// entry, the claim as the claim returned it (its expiry moved on by a renewal), the completion's
/// `last_finished_at` (the runner's) and next run (the store's reading plus the interval), and no
/// claim after a release. Another task of the namespace is its own row. A claim owner written
/// outside the store fails the read.
pub(super) async fn find_reads_each_step_of_a_task(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = store_on(&db).await;
    let start = at(0, 123_456);
    assert_eq!(store.find(&KEY).await.expect("find"), None);

    store
        .at(start)
        .ensure_scheduled_task(entry())
        .await
        .expect("catalog row");
    let catalogued = ScheduledTaskSnapshot {
        key: KEY.clone(),
        display_name: "Cleanup".to_owned(),
        next_run_at: start,
        claim: None,
        last_claimed_at: None,
        last_finished_at: None,
    };
    assert_eq!(
        store.find(&KEY).await.expect("find").as_ref(),
        Some(&catalogued)
    );

    let claim = store
        .at(start)
        .claim_scheduled_task(request(&owner("runtime-a")))
        .await
        .expect("claim")
        .expect("due");
    let claimed = ScheduledTaskSnapshot {
        claim: Some(claim.clone()),
        last_claimed_at: Some(start),
        ..catalogued.clone()
    };
    assert_eq!(
        store.find(&KEY).await.expect("find").as_ref(),
        Some(&claimed)
    );

    let renewed_at = start + chrono::Duration::seconds(10);
    assert_eq!(
        store
            .at(renewed_at)
            .renew_scheduled_task_claim(ScheduledTaskClaimRenewal {
                claim: &claim,
                claim_ttl: CLAIM_TTL,
            })
            .await
            .expect("renew"),
        FencedWrite::Applied
    );
    let renewed = store.find(&KEY).await.expect("find").expect("row");
    assert_eq!(
        renewed.claim.as_ref().map(|held| held.claim_expires_at),
        Some(renewed_at + chrono::Duration::from_std(CLAIM_TTL).expect("ttl"))
    );
    assert_eq!(
        renewed
            .claim
            .as_ref()
            .map(|held| (&held.owner_id, held.claimed_at)),
        Some((&claim.owner_id, claim.claimed_at)),
        "a renewal keeps the claim"
    );

    let finished_at = start + chrono::Duration::seconds(20);
    let completed_at = start + chrono::Duration::seconds(25);
    let next_run_at = completed_at + chrono::Duration::hours(1);
    assert_eq!(
        store
            .at(completed_at)
            .complete_scheduled_task(ScheduledTaskCompletion {
                claim: claim.clone(),
                outcome: ScheduledRunOutcome::Idle,
                started_at: finished_at,
                finished_at,
                interval: std::time::Duration::from_hours(1),
            })
            .await
            .expect("complete"),
        FencedWrite::Applied
    );
    let completed = ScheduledTaskSnapshot {
        next_run_at,
        claim: None,
        last_finished_at: Some(finished_at),
        ..claimed.clone()
    };
    assert_eq!(
        store.find(&KEY).await.expect("find").as_ref(),
        Some(&completed)
    );
    after_the_first_run(&db, &store, completed).await;
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The steps after the first completed run (`completed`): a release, another key, a later claim
/// read back whole, and a claim owner written outside the store.
async fn after_the_first_run(
    db: &DatabaseConnection,
    store: &Tasks,
    completed: ScheduledTaskSnapshot,
) {
    let next_run_at = completed.next_run_at;
    // Claimed and released: the claim is gone, the last run stays.
    let second = store
        .at(next_run_at)
        .claim_scheduled_task(request(&owner("runtime-b")))
        .await
        .expect("claim")
        .expect("due again");
    assert_eq!(
        store
            .at(next_run_at)
            .release_scheduled_task_claim(&second)
            .await
            .expect("release"),
        FencedWrite::Applied
    );
    assert_eq!(
        store.find(&KEY).await.expect("find").as_ref(),
        Some(&ScheduledTaskSnapshot {
            last_claimed_at: Some(next_run_at),
            ..completed
        })
    );

    // Another task of the same namespace is its own row.
    let other = ScheduledTaskKey::new(NAMESPACE, ScheduledTaskName::new("other"));
    assert_eq!(store.find(&other).await.expect("find"), None);

    // A claim owner written outside the store is refused, not passed on unchecked.
    let claim = store
        .at(next_run_at)
        .claim_scheduled_task(request(&owner("runtime-c")))
        .await
        .expect("claim")
        .expect("due");
    assert_eq!(
        store
            .find(&KEY)
            .await
            .expect("find")
            .and_then(|row| row.claim),
        Some(claim)
    );
    db.execute_sql(&format!(
        "UPDATE {TABLE} SET claim_owner_id = 'not a runtime id'"
    ))
    .await
    .expect("corrupt the owner");
    let error = store.find(&KEY).await.expect_err("an invalid owner");
    assert!(
        matches!(error, ScheduledTaskStoreError::Database(_)),
        "{error:?}"
    );
}

static RECORDED: ScheduledTaskKey =
    ScheduledTaskKey::new(NAMESPACE, ScheduledTaskName::new("recorded"));
static REAL: ScheduledTaskKey = ScheduledTaskKey::new(NAMESPACE, ScheduledTaskName::new("real"));

/// [`RECORDED`] with `outcome`, through `record_run`.
async fn record(store: &ScheduledTaskDbStore, outcome: ScheduledRunOutcome) -> FencedWrite {
    store
        .record_run(
            ScheduledTaskCatalogEntry {
                key: &RECORDED,
                display_name: "Check",
            },
            outcome,
        )
        .await
        .expect("record")
}

/// A run of [`REAL`] by hand, as a runner does: ensure, claim, complete at `when` with
/// `record_run`'s one-second interval.
async fn run_by_hand(store: &Tasks, when: DateTime<Utc>, outcome: ScheduledRunOutcome) {
    store
        .at(when)
        .ensure_scheduled_task(ScheduledTaskCatalogEntry {
            key: &REAL,
            display_name: "Check",
        })
        .await
        .expect("ensure");
    let claim = store
        .claim_scheduled_task(ScheduledTaskClaimRequest {
            key: &REAL,
            owner_id: &owner("runtime-a"),
            claim_ttl: CLAIM_TTL,
        })
        .await
        .expect("claim")
        .expect("due");
    assert_eq!(
        store
            .complete_scheduled_task(ScheduledTaskCompletion {
                claim,
                outcome,
                started_at: when,
                finished_at: when,
                interval: Duration::from_secs(1),
            })
            .await
            .expect("complete"),
        FencedWrite::Applied
    );
}

/// `record_run` (#819) leaves what a real run leaves: for each outcome, [`RECORDED`] recorded
/// with it and [`REAL`] run by hand at the same reading read back the same through `statuses`
/// and `events`.
pub(super) async fn record_run_matches_a_real_run(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = store_on(&db).await;
    let outcomes = [
        ScheduledRunOutcome::Worked {
            summary: "removed 2 rows".to_owned(),
        },
        ScheduledRunOutcome::Degraded {
            code: "partial",
            text: "the cache answers slowly".to_owned(),
        },
        ScheduledRunOutcome::Failed {
            code: "storage",
            text: "down".to_owned(),
        },
        ScheduledRunOutcome::Idle,
    ];
    for (step, outcome) in outcomes.into_iter().enumerate() {
        let when = at(
            <i64 as TryFrom<usize>>::try_from(step).expect("step") * 60,
            0,
        );
        let recorded = record(store.at(when), outcome.clone()).await;
        assert_eq!(recorded, FencedWrite::Applied, "step {step}");
        run_by_hand(&store, when, outcome).await;

        let statuses = store.statuses(&NAMESPACE).await.expect("statuses");
        let [real, recorded] = statuses.as_slice() else {
            panic!("two tasks: {statuses:?}");
        };
        assert_eq!(
            aster_forge_tasks::ScheduledTaskStatus {
                name: real.name.clone(),
                ..recorded.clone()
            },
            *real,
            "step {step}"
        );
        let events = store
            .events(&NAMESPACE, PageLimit::new(100, u64::MAX), None)
            .await
            .expect("events");
        let of = |name: &str| {
            events
                .items
                .iter()
                .filter(|event| event.task_name == name)
                .map(|event| (event.kind.clone(), event.started_at, event.finished_at))
                .collect::<Vec<_>>()
        };
        assert_eq!(of("recorded"), of("real"), "step {step}");
    }
    let events = store
        .events(&NAMESPACE, PageLimit::new(100, u64::MAX), None)
        .await
        .expect("events");
    assert_eq!(
        events.total, 6,
        "worked, degraded and recovered, for each task"
    );

    db.close().await.expect("close");
    database.cleanup().await;
}

/// `record_run` records nothing while the task is not due or another claim holds it, and records
/// the run once the task is due and free.
pub(super) async fn record_run_waits_for_a_due_free_task(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = store_on(&db).await;
    assert_eq!(
        record(store.at(at(0, 0)), ScheduledRunOutcome::Idle).await,
        FencedWrite::Applied
    );
    let last = store.find(&RECORDED).await.expect("find").expect("row");
    let early = last.next_run_at - chrono::Duration::milliseconds(1);
    assert_eq!(
        record(store.at(early), ScheduledRunOutcome::Idle).await,
        FencedWrite::Fenced,
        "not due yet"
    );
    assert_eq!(
        store.find(&RECORDED).await.expect("find").expect("row"),
        last,
        "nothing recorded"
    );

    let held = store
        .at(last.next_run_at)
        .claim_scheduled_task(ScheduledTaskClaimRequest {
            key: &RECORDED,
            owner_id: &owner("runtime-b"),
            claim_ttl: CLAIM_TTL,
        })
        .await
        .expect("claim")
        .expect("due");
    let claimed = store.find(&RECORDED).await.expect("find").expect("row");
    assert_eq!(
        record(&store, ScheduledRunOutcome::Idle).await,
        FencedWrite::Fenced,
        "another claim holds it"
    );
    assert_eq!(
        store.find(&RECORDED).await.expect("find").expect("row"),
        claimed,
        "nothing recorded"
    );

    assert_eq!(
        store
            .release_scheduled_task_claim(&held)
            .await
            .expect("release"),
        FencedWrite::Applied
    );
    assert_eq!(
        record(&store, ScheduledRunOutcome::Idle).await,
        FencedWrite::Applied,
        "due and free"
    );

    db.close().await.expect("close");
    database.cleanup().await;
}
