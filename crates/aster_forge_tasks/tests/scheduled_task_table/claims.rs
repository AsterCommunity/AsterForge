//! Round trips, claim renewal, completion and expiry, and catalog limits.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// Ensure, claim, renew, release, claim again, complete: each step through the trait, each fence
/// checked on both sides. Microsecond `now` values exercise the backends' timestamp precision in
/// the claim-timestamp predicate.
pub(super) async fn the_store_round_trip(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = store_on(&db).await;
    let now = at(0, 123_456);
    store
        .at(now)
        .ensure_scheduled_task(entry())
        .await
        .expect("catalog row");
    // Ensuring again, an hour later, keeps the schedule and only refreshes the display name.
    store
        .at(now + chrono::Duration::hours(1))
        .ensure_scheduled_task(ScheduledTaskCatalogEntry {
            display_name: "Cleanup v2",
            ..entry()
        })
        .await
        .expect("refresh");
    let task_id = KEY.id();
    assert_eq!(task_id, "com.astercosm.forge.test:cleanup");
    assert_eq!(
        column(&db, &task_id, "display_name").await.as_deref(),
        Some("Cleanup v2")
    );

    let claim = store
        .at(now)
        .claim_scheduled_task(request(&owner("runtime-a")))
        .await
        .expect("claim")
        .expect("due");
    assert_eq!(claim.key, KEY);
    assert_eq!(claim.owner_id, owner("runtime-a"));
    assert_eq!(claim.claimed_at, now);
    assert!(
        store
            .at(now)
            .claim_scheduled_task(request(&owner("runtime-b")))
            .await
            .expect("claim")
            .is_none(),
        "a fresh claim blocks other runtimes"
    );

    let wrong_owner = renew_only_the_current_claim(&store, &claim, now).await;

    // Release: a stale release leaves the live claim; the owner's release keeps the firing due.
    assert_eq!(
        store
            .at(now)
            .release_scheduled_task_claim(&wrong_owner)
            .await
            .expect("release"),
        FencedWrite::Fenced
    );
    assert!(
        store
            .at(now)
            .claim_scheduled_task(request(&owner("runtime-b")))
            .await
            .expect("claim")
            .is_none(),
        "a stale release leaves the live claim alone"
    );
    assert_eq!(
        store
            .at(now)
            .release_scheduled_task_claim(&claim)
            .await
            .expect("release"),
        FencedWrite::Applied
    );
    let taken = store
        .at(now + chrono::Duration::seconds(1))
        .claim_scheduled_task(request(&owner("runtime-b")))
        .await
        .expect("claim")
        .expect("released firing is claimable at once");
    assert_eq!(taken.scheduled_at, claim.scheduled_at, "next_run_at kept");
    assert_eq!(
        store
            .at(now)
            .release_scheduled_task_claim(&claim)
            .await
            .expect("release"),
        FencedWrite::Fenced,
        "the old owner's late release cannot clear the new claim"
    );

    complete_only_the_current_claim(&store, &claim, taken, now).await;
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Renewal: a stale owner or claim timestamp matches nothing; the owner renews. Returns the
/// claim with the wrong owner, for the release checks.
async fn renew_only_the_current_claim(
    store: &Tasks,
    claim: &ScheduledTaskClaim,
    now: DateTime<Utc>,
) -> ScheduledTaskClaim {
    let mut wrong_owner = claim.clone();
    wrong_owner.owner_id = owner("runtime-b");
    let mut wrong_time = claim.clone();
    wrong_time.claimed_at += chrono::Duration::microseconds(1);
    for stale in [&wrong_owner, &wrong_time] {
        assert_eq!(
            store
                .at(now + chrono::Duration::seconds(10))
                .renew_scheduled_task_claim(ScheduledTaskClaimRenewal {
                    claim: stale,
                    claim_ttl: CLAIM_TTL,
                })
                .await
                .expect("renew"),
            FencedWrite::Fenced
        );
    }
    assert_eq!(
        store
            .at(now + chrono::Duration::seconds(10))
            .renew_scheduled_task_claim(ScheduledTaskClaimRenewal {
                claim,
                claim_ttl: CLAIM_TTL,
            })
            .await
            .expect("renew"),
        FencedWrite::Applied
    );
    wrong_owner
}

/// Completion: only the current claim completes, and only by advancing the schedule; the
/// firing is due again exactly at the store's reading when it completed plus the interval.
async fn complete_only_the_current_claim(
    store: &Tasks,
    superseded: &ScheduledTaskClaim,
    taken: ScheduledTaskClaim,
    now: DateTime<Utc>,
) {
    let completed_at = now + chrono::Duration::seconds(2);
    let interval = std::time::Duration::from_hours(1);
    assert_eq!(
        store
            .at(completed_at)
            .complete_scheduled_task(ScheduledTaskCompletion {
                claim: superseded.clone(),
                outcome: ScheduledRunOutcome::Idle,
                started_at: now + chrono::Duration::seconds(1),
                finished_at: now + chrono::Duration::seconds(1),
                interval,
            })
            .await
            .expect("complete"),
        FencedWrite::Fenced,
        "the superseded claim cannot complete"
    );
    // A reading more than the interval behind the claimed due time would make the firing due
    // again at once.
    let not_advancing = store
        .at(taken.scheduled_at - chrono::Duration::hours(2))
        .complete_scheduled_task(ScheduledTaskCompletion {
            claim: taken.clone(),
            outcome: ScheduledRunOutcome::Idle,
            started_at: now + chrono::Duration::seconds(1),
            finished_at: now + chrono::Duration::seconds(1),
            interval,
        })
        .await
        .expect_err("next run must advance");
    assert!(matches!(
        not_advancing,
        ScheduledTaskStoreError::InvalidEntry {
            field: ScheduledTaskField::NextRunAt,
            problem: ScheduledTaskFieldProblem::NotAfterScheduledAt,
        }
    ));
    assert_eq!(
        store
            .at(completed_at)
            .complete_scheduled_task(ScheduledTaskCompletion {
                claim: taken,
                outcome: ScheduledRunOutcome::Idle,
                started_at: now + chrono::Duration::seconds(1),
                finished_at: now + chrono::Duration::seconds(1),
                interval,
            })
            .await
            .expect("complete"),
        FencedWrite::Applied
    );
    let next_run_at = completed_at + chrono::Duration::hours(1);
    assert!(
        store
            .at(next_run_at - chrono::Duration::microseconds(1))
            .claim_scheduled_task(request(&owner("runtime-a")))
            .await
            .expect("claim")
            .is_none(),
        "not due before the next run"
    );
    assert!(
        store
            .at(next_run_at)
            .claim_scheduled_task(request(&owner("runtime-a")))
            .await
            .expect("claim")
            .is_some(),
        "due exactly at the next run"
    );
}

/// The claim expiry is the exact takeover boundary: one microsecond before it the claim blocks,
/// at it another runtime takes over.
pub(super) async fn claim_expiry_is_the_exact_takeover_boundary(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = store_on(&db).await;
    let now = at(0, 250_000);
    store
        .at(now)
        .ensure_scheduled_task(entry())
        .await
        .expect("row");
    let claim = store
        .at(now)
        .claim_scheduled_task(request(&owner("runtime-a")))
        .await
        .expect("claim")
        .expect("due");
    let expiry = claim.claim_expires_at;
    assert_eq!(expiry, now + chrono::Duration::seconds(30));
    assert!(
        store
            .at(expiry - chrono::Duration::microseconds(1))
            .claim_scheduled_task(request(&owner("runtime-b")))
            .await
            .expect("claim")
            .is_none()
    );
    let taken: ScheduledTaskClaim = store
        .at(expiry)
        .claim_scheduled_task(request(&owner("runtime-b")))
        .await
        .expect("claim")
        .expect("expired claim is reclaimable");
    assert_eq!(taken.owner_id, owner("runtime-b"));
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The builder cap is not a substitute for checking the store's reading on every write.
pub(super) async fn claim_and_renew_refuse_unstorable_expiries_without_writing(backend: Backend) {
    use aster_forge_utils::time::LATEST_STORABLE;

    let (database, db) = backend.open().await;
    let store = store_on(&db).await;
    let owner_id = owner("runtime-a");
    let ttl = Duration::from_hours(366 * 24);
    let last = LATEST_STORABLE - chrono::Duration::days(366);
    let micro = chrono::Duration::microseconds(1);
    let claim_for = |claim_ttl| ScheduledTaskClaimRequest {
        claim_ttl,
        ..request(&owner_id)
    };
    store
        .at(last - micro)
        .ensure_scheduled_task(entry())
        .await
        .expect("row");
    let initial = store.find(&KEY).await.expect("catalog").expect("row");
    let overflow = [
        (last, ttl + Duration::from_nanos(1)),
        (last, Duration::MAX),
        (last + micro, ttl),
    ];
    for (now, refused) in overflow {
        assert!(matches!(
            store.at(now).claim_scheduled_task(claim_for(refused)).await,
            Err(ScheduledTaskStoreError::ClaimExpiryOverflow)
        ));
        assert_eq!(
            store.find(&KEY).await.expect("catalog").as_ref(),
            Some(&initial)
        );
    }

    let claim = store
        .at(last - micro)
        .claim_scheduled_task(claim_for(ttl))
        .await
        .expect("claim")
        .expect("due");
    assert_eq!(claim.claim_expires_at, LATEST_STORABLE - micro);
    let renewal = |claim_ttl| ScheduledTaskClaimRenewal {
        claim: &claim,
        claim_ttl,
    };
    assert_eq!(
        store
            .at(last)
            .renew_scheduled_task_claim(renewal(ttl))
            .await
            .expect("renew"),
        FencedWrite::Applied
    );
    let renewed = store.find(&KEY).await.expect("catalog").expect("row");
    assert_eq!(
        renewed.claim.as_ref().expect("claim").claim_expires_at,
        LATEST_STORABLE
    );
    for (now, refused) in overflow {
        assert!(matches!(
            store
                .at(now)
                .renew_scheduled_task_claim(renewal(refused))
                .await,
            Err(ScheduledTaskStoreError::ClaimExpiryOverflow)
        ));
        assert_eq!(
            store.find(&KEY).await.expect("catalog").as_ref(),
            Some(&renewed)
        );
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The longest key fills the id column exactly on every backend, and keys whose parts differ
/// only in where a segment ends are distinct rows: the id is unambiguous.
pub(super) async fn catalog_limits_and_distinct_keys(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = store_on(&db).await;
    let mut namespace = String::from("com.");
    while namespace.len() + 61 < REVERSE_DNS_MAX_LEN {
        namespace.push_str(&"n".repeat(60));
        namespace.push('.');
    }
    let namespace = long(&namespace, REVERSE_DNS_MAX_LEN);
    let longest = ScheduledTaskKey::new(
        ReverseDns::parse(&namespace).expect("longest namespace"),
        ScheduledTaskName::parse(&long("t", SCHEDULED_TASK_NAME_MAX_LEN)).expect("longest name"),
    );
    assert_eq!(longest.id().len(), SCHEDULED_TASK_ID_MAX_LEN);
    let split = |namespace: &'static str, name: &'static str| {
        ScheduledTaskKey::new(ReverseDns::new(namespace), ScheduledTaskName::new(name))
    };
    let keys = [
        longest,
        split("com.example.a", "b"),
        split("com.example", "a-b"),
        split("com.example_a", "b"),
    ];
    for key in &keys {
        store
            .at(at(60, 999_999))
            .ensure_scheduled_task(ScheduledTaskCatalogEntry {
                key,
                display_name: &long("Display ", 191),
            })
            .await
            .expect("ensure task");
        assert_eq!(
            column(&db, &key.id(), "namespace").await.as_deref(),
            Some(key.namespace().as_str())
        );
        assert_eq!(
            column(&db, &key.id(), "task_name").await.as_deref(),
            Some(key.name().as_str())
        );
        let claim = store
            .at(at(61, 0))
            .claim_scheduled_task(ScheduledTaskClaimRequest {
                key,
                owner_id: &owner("runtime-a"),
                claim_ttl: CLAIM_TTL,
            })
            .await
            .expect("claim")
            .expect("due");
        assert_eq!(&claim.key, key);
    }
    assert_eq!(count_rows(&db, TABLE).await, 4);
    db.close().await.expect("close");
    database.cleanup().await;
}
