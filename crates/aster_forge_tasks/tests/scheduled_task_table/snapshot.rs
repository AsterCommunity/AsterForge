//! The test-support read `find` (feature `test-support`): a catalogued task's state through every
//! step a runtime takes.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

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
