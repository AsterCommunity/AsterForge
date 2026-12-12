//! Renewing claims, the store clock and database error sources.

use super::*;

#[tokio::test]
async fn renew_claim_requires_matching_owner_and_claim_timestamp() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .at(now)
        .ensure_scheduled_task(entry())
        .await
        .expect("scheduled task should insert");
    let claim = store
        .at(now)
        .claim_scheduled_task(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-a"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("claim should succeed")
        .expect("task should be due");

    let mut wrong_owner = claim.clone();
    wrong_owner.owner_id = owner("runtime-b");
    assert_eq!(
        store
            .at(now + ChronoDuration::seconds(10))
            .renew_scheduled_task_claim(ScheduledTaskClaimRenewal {
                claim: &wrong_owner,
                claim_ttl: std::time::Duration::from_secs(30),
            })
            .await
            .expect("wrong owner renewal should query"),
        FencedWrite::Fenced
    );

    let mut wrong_claim_time = claim.clone();
    wrong_claim_time.claimed_at += ChronoDuration::seconds(1);
    assert_eq!(
        store
            .at(now + ChronoDuration::seconds(10))
            .renew_scheduled_task_claim(ScheduledTaskClaimRenewal {
                claim: &wrong_claim_time,
                claim_ttl: std::time::Duration::from_secs(30),
            })
            .await
            .expect("wrong claim timestamp renewal should query"),
        FencedWrite::Fenced
    );
}

#[tokio::test]
async fn renew_claim_after_expiry_without_contestation_revives_claim() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .at(now)
        .ensure_scheduled_task(entry())
        .await
        .expect("scheduled task should insert");
    let claim = store
        .at(now)
        .claim_scheduled_task(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-a"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("claim should succeed")
        .expect("task should be due");

    // The ownership row is untouched past expiry, so a stalled worker that
    // recovers before anyone reclaims resumes its own claim instead of
    // abandoning the firing to a duplicate execution.
    assert_eq!(
        store
            .at(now + ChronoDuration::seconds(40))
            .renew_scheduled_task_claim(ScheduledTaskClaimRenewal {
                claim: &claim,
                claim_ttl: std::time::Duration::from_secs(30),
            })
            .await
            .expect("late renewal should succeed while the row is uncontested"),
        FencedWrite::Applied
    );
}

#[tokio::test]
async fn renew_claim_rejects_zero_ttl() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .at(now)
        .ensure_scheduled_task(entry())
        .await
        .expect("scheduled task should insert");
    let claim = store
        .at(now)
        .claim_scheduled_task(ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id: &owner("runtime-a"),
            claim_ttl: std::time::Duration::from_secs(30),
        })
        .await
        .expect("claim should succeed")
        .expect("task should be due");

    let error = store
        .at(now + ChronoDuration::seconds(10))
        .renew_scheduled_task_claim(ScheduledTaskClaimRenewal {
            claim: &claim,
            claim_ttl: std::time::Duration::ZERO,
        })
        .await
        .expect_err("zero TTL renewal should be rejected");
    assert!(matches!(
        error,
        ScheduledTaskStoreError::InvalidEntry {
            field: ScheduledTaskField::ClaimTtl,
            problem: ScheduledTaskFieldProblem::Zero,
        }
    ));
}

/// Every call reads the store's own clock: a reading no backend stores is refused before anything
/// is written, and a claim whose expiry would pass the latest storable time is refused too.
#[tokio::test]
async fn calls_read_the_store_clock_and_refuse_an_unstorable_time() {
    use aster_forge_utils::time::{LATEST_STORABLE, TimestampProblem};

    let store = sqlite_store().await;
    let before_epoch = DateTime::UNIX_EPOCH - ChronoDuration::microseconds(1);
    let refused = store
        .at(before_epoch)
        .ensure_scheduled_task(entry())
        .await
        .expect_err("a pre-epoch reading");
    assert!(matches!(
        refused,
        ScheduledTaskStoreError::Clock(TimestampProblem::BeforeUnixEpoch)
    ));
    assert!(
        Entity::find_by_id(KEY.id())
            .one(&store.db)
            .await
            .expect("query")
            .is_none(),
        "nothing was written"
    );

    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    store
        .at(now)
        .ensure_scheduled_task(entry())
        .await
        .expect("scheduled task should insert");
    let runtime_a = owner("runtime-a");
    let request = |claim_ttl| ScheduledTaskClaimRequest {
        key: &KEY,
        owner_id: &runtime_a,
        claim_ttl,
    };
    assert!(matches!(
        store
            .at(before_epoch)
            .claim_scheduled_task(request(std::time::Duration::from_secs(30)))
            .await,
        Err(ScheduledTaskStoreError::Clock(
            TimestampProblem::BeforeUnixEpoch
        ))
    ));
    // At the last storable microsecond nothing is left for a claim of one more.
    let latest = (LATEST_STORABLE - now).to_std().expect("a positive span");
    assert!(matches!(
        store
            .at(now)
            .claim_scheduled_task(request(latest + std::time::Duration::from_micros(1)))
            .await,
        Err(ScheduledTaskStoreError::ClaimExpiryOverflow)
    ));
    let claim = store
        .at(now)
        .claim_scheduled_task(request(latest))
        .await
        .expect("a claim expiring at the latest storable time")
        .expect("due");
    assert_eq!(claim.claimed_at, now);
    assert_eq!(claim.claim_expires_at, LATEST_STORABLE);
    assert_eq!(
        stored_task(&store).await.claim_expires_at,
        Some(LATEST_STORABLE)
    );
}

/// A TTL below the stored precision rounds up: the claim ends one microsecond after the
/// reading, exactly like a one-microsecond TTL, so another runtime claiming at the same reading
/// stays out and one a microsecond later takes over.
#[tokio::test]
async fn a_sub_microsecond_claim_ttl_rounds_up_and_still_excludes() {
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    for ttl in [
        std::time::Duration::from_nanos(1),
        std::time::Duration::from_micros(1),
    ] {
        let store = sqlite_store().await;
        store
            .at(now)
            .ensure_scheduled_task(entry())
            .await
            .expect("scheduled task should insert");
        let (runtime_a, runtime_b) = (owner("runtime-a"), owner("runtime-b"));
        let request = |owner_id| ScheduledTaskClaimRequest {
            key: &KEY,
            owner_id,
            claim_ttl: ttl,
        };
        let claim = store
            .at(now)
            .claim_scheduled_task(request(&runtime_a))
            .await
            .expect("claim")
            .expect("due");
        assert_eq!(
            claim.claim_expires_at,
            now + ChronoDuration::microseconds(1),
            "{ttl:?}"
        );
        assert!(
            store
                .at(now)
                .claim_scheduled_task(request(&runtime_b))
                .await
                .expect("claim")
                .is_none(),
            "{ttl:?}: the claim excludes others at the same reading"
        );
        assert!(
            store
                .at(now + ChronoDuration::microseconds(1))
                .claim_scheduled_task(request(&runtime_b))
                .await
                .expect("claim")
                .is_some(),
            "{ttl:?}: taken over once it has expired"
        );
    }
}

/// A database failure keeps Forge's classification as the source, and the display text names
/// the operation, not the driver message.
#[test]
fn database_errors_are_sources_not_display_text() {
    use std::error::Error as _;
    let error = ScheduledTaskStoreError::from(aster_forge_db::DbError::from(
        sea_orm::DbErr::Custom("driver says no".to_owned()),
    ));
    assert_eq!(
        error.to_string(),
        "the scheduled task database operation failed"
    );
    assert!(matches!(error, ScheduledTaskStoreError::Database(_)));
    // The driver text stays inside the `DriverError`: not in `Debug`, nor in any source (#261).
    assert!(error.source().is_some());
    let shown = rendered(&error);
    assert!(!shown.contains("driver says no"), "{shown}");
    assert!(
        ScheduledTaskStoreError::ClaimExpiryOverflow
            .source()
            .is_none()
    );
}
