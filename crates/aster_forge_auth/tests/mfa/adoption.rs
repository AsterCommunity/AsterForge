//! Adopting product secrets, stored timestamp ranges and label validation.

use super::*;

/// A product's own secret, decrypted with its key and context (here `AsterDrive`'s v1 fixture),
/// is adopted as the active secret and verifies; a secret of the wrong size is refused.
pub(super) async fn a_product_secret_is_adopted(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let drive_secret = aster_forge_crypto::decrypt_secret(
        b"forge-secret-envelope-test-master-key",
        b"asterdrive:mfa-secret:v1",
        b"mfa_factor:7:totp",
        "v1:AAECAwQFBgcICQoL:pt1VIrNAcBeWaV0OT5oopWy1VJSEeAF3WeFu3yRJ_EE",
    )
    .expect("AsterDrive's fixture");
    let enabled = chrono::DateTime::from_timestamp(T0 - 86_400, 0).expect("time");
    in_txn!(&db, ALICE, |auth| store.adopt_totp_secret_in(
        &auth,
        &drive_secret,
        enabled,
        None
    ))
    .expect("adopt");
    assert_eq!(
        verify(
            &db,
            &store,
            ALICE,
            &ample().await,
            &raw_code_at(&drive_secret, T0)
        )
        .await,
        SecondFactorOutcome::Accepted
    );
    assert_eq!(
        store.status(ALICE).await.expect("status").totp_enabled_at,
        Some(enabled)
    );
    for length in [15, 65] {
        let error = committed!(&db, BOB, |auth| store.adopt_totp_secret_in(
            &auth,
            &vec![1_u8; length],
            enabled,
            None
        ))
        .expect_err("wrong size");
        assert!(
            matches!(
                error,
                MfaStoreError::InvalidEntry {
                    field: MfaField::AdoptedSecret,
                    problem: MfaFieldProblem::OutOfRange { min: 16, max: 64 }
                }
            ),
            "{error:?}"
        );
    }
    assert_eq!(
        store.status(BOB).await.expect("status").totp_enabled_at,
        None
    );
    assert_eq!(
        count_rows(&db, TOTP_TABLE, BOB).await,
        0,
        "an InvalidEntry is refused before the factor row's lock, so not even an empty row stays"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The product's replay state is carried over: a code the product accepted just before the
/// import (the latest step in its used-step records is the high-water mark) is rejected after
/// it, and the next step's code is accepted. Without a mark the same code is accepted, which is
/// why `None` needs the product's TOTP verification stopped for 90 s first. A mark after the
/// current window is refused after the factor row's lock: rolled back, nothing stays; committed
/// anyway, only the empty factor row the lock inserted stays, and no factor.
pub(super) async fn an_adopted_secret_keeps_the_product_replay_state(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let clock = TestClock::at(T0 + 7);
    let store = ready_store(&db, clock.clone()).await;
    let budget = ample().await;
    let enabled = chrono::DateTime::from_timestamp(T0 - 86_400, 0).expect("time");
    let current = TotpStep::containing(clock.now()).expect("after 1970");
    // The product accepted the code of the current step, then the import runs.
    let accepted = raw_code_at(FIXED, clock.now());
    let next = raw_code_at(FIXED, clock.now() + STEP);
    in_txn!(&db, ALICE, |auth| store.adopt_totp_secret_in(
        &auth,
        FIXED,
        enabled,
        Some(current)
    ))
    .expect("adopt with the product's mark");
    assert_eq!(
        verify(&db, &store, ALICE, &budget, &accepted).await,
        SecondFactorOutcome::Rejected,
        "the code the product accepted is spent"
    );
    assert_eq!(
        verify(&db, &store, ALICE, &budget, &next).await,
        SecondFactorOutcome::Accepted
    );
    // Without a mark the replay marker starts empty.
    in_txn!(&db, BOB, |auth| store
        .adopt_totp_secret_in(&auth, FIXED, enabled, None))
    .expect("adopt without a mark");
    assert_eq!(
        verify(&db, &store, BOB, &budget, &accepted).await,
        SecondFactorOutcome::Accepted
    );
    // The last step of the window is a valid mark; one after it is not.
    let carol = AccountId::new(9);
    let last = TotpStep::new(current.get() + 1).expect("step");
    in_txn!(&db, carol, |auth| store.adopt_totp_secret_in(
        &auth,
        FIXED,
        enabled,
        Some(last)
    ))
    .expect("the window's last step");
    assert_eq!(
        verify(&db, &store, carol, &budget, &next).await,
        SecondFactorOutcome::Rejected
    );
    let dave = AccountId::new(10);
    let after = TotpStep::new(current.get() + 2).expect("step");
    let error = in_txn!(&db, dave, |auth| store.adopt_totp_secret_in(
        &auth,
        FIXED,
        enabled,
        Some(after)
    ))
    .expect_err("after the window");
    assert!(
        matches!(error, MfaStoreError::AdoptedStepAfterTheWindow),
        "{error:?}"
    );
    assert_eq!(count_rows(&db, TOTP_TABLE, dave).await, 0, "rolled back");
    let error = committed!(&db, dave, |auth| store.adopt_totp_secret_in(
        &auth,
        FIXED,
        enabled,
        Some(after)
    ))
    .expect_err("after the window");
    assert!(
        matches!(error, MfaStoreError::AdoptedStepAfterTheWindow),
        "{error:?}"
    );
    assert_eq!(
        count_rows(&db, TOTP_TABLE, dave).await,
        1,
        "committed anyway: the empty factor row the lock inserted"
    );
    assert_eq!(
        store.status(dave).await.expect("status"),
        MfaStatus {
            totp_enabled_at: None,
            totp_enrollment_staged: false,
            recovery_codes_remaining: 0
        },
        "and no factor"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Timestamps stay in the one range every backend stores, the shared check's 1000-01-01T00:00:00
/// to `LATEST_STORABLE` (9999-12-31T23:59:59.499999, `MySQL`'s documented `DATETIME` range, the
/// strictest): an adopted `enabled_at` at both bounds is stored and read back exactly, one
/// microsecond outside is refused, and so is one inside a leap second; a clock before the epoch,
/// or so late that an enrolment's expiry would pass `LATEST_STORABLE` (by one microsecond), is
/// `Clock`, with nothing written.
pub(super) async fn timestamps_stay_in_the_stored_range(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let secret = [3_u8; 20];
    let first = chrono::DateTime::from_timestamp_micros(-30_610_224_000_000_000).expect("time");
    let last = chrono::DateTime::from_timestamp_micros(253_402_300_799_499_999).expect("time");
    for (account, at) in [(ALICE, first), (BOB, last)] {
        in_txn!(&db, account, |auth| store
            .adopt_totp_secret_in(&auth, &secret, at, None))
        .expect("a bound is stored");
        assert_eq!(
            store.status(account).await.expect("status").totp_enabled_at,
            Some(at)
        );
    }
    for at in [
        first - chrono::Duration::microseconds(1),
        last + chrono::Duration::microseconds(1),
    ] {
        let error = committed!(&db, AccountId::new(9), |auth| store
            .adopt_totp_secret_in(&auth, &secret, at, None))
        .expect_err("outside the stored range");
        assert!(
            matches!(
                error,
                MfaStoreError::InvalidEntry {
                    field: MfaField::AdoptedEnabledAt,
                    problem: MfaFieldProblem::Timestamp(
                        TimestampProblem::BeforeYear1000 | TimestampProblem::AfterYear9999
                    )
                }
            ),
            "{error:?}"
        );
    }
    let leap = chrono::NaiveDate::from_ymd_opt(2016, 12, 31)
        .and_then(|date| date.and_hms_nano_opt(23, 59, 59, 1_000_000_000))
        .expect("leap second")
        .and_utc();
    let error = committed!(&db, AccountId::new(9), |auth| store
        .adopt_totp_secret_in(&auth, &secret, leap, None))
    .expect_err("inside a leap second");
    assert!(
        matches!(
            error,
            MfaStoreError::InvalidEntry {
                field: MfaField::AdoptedEnabledAt,
                problem: MfaFieldProblem::Timestamp(TimestampProblem::LeapSecond)
            }
        ),
        "{error:?}"
    );
    // The latest microsecond to stage: its enrolment expiry is exactly `LATEST_STORABLE`; one
    // microsecond later is `Clock`.
    let ttl = chrono::TimeDelta::from_std(TOTP_ENROLLMENT_TTL).expect("ttl");
    clock.0.set(LATEST_STORABLE - ttl);
    let enrollment = stage(&db, &store, AccountId::new(12)).await;
    assert_eq!(enrollment.expires_at(), LATEST_STORABLE);
    clock.0.advance(chrono::TimeDelta::microseconds(1));
    let error = committed!(&db, AccountId::new(13), |auth| store
        .stage_totp_in(&auth, "Aster", "alice"))
    .expect_err("one microsecond too late");
    assert!(matches!(error, MfaStoreError::Clock), "{error:?}");
    // A whole-second clock: the latest second to stage expires at 9999-12-31T23:59:59Z.
    let last_second = 253_402_300_799;
    let latest = last_second - 300;
    clock.set(latest);
    let enrollment = stage(&db, &store, AccountId::new(10)).await;
    assert_eq!(enrollment.expires_at().timestamp(), last_second);
    // Review regression (local round 2): confirming later is not a clock error, up to the last
    // second every backend stores; the staged secret is simply confirmable until it expires.
    clock.set(latest + 299);
    let code = code_at(enrollment.secret_base32(), clock.now());
    assert_eq!(
        confirm(&db, &store, AccountId::new(10), &ample().await, &code).await,
        SecondFactorOutcome::Accepted
    );
    for too_late_or_early in [latest + 1, last_second + 1, -1] {
        clock.set(too_late_or_early);
        let error = committed!(&db, AccountId::new(11), |auth| store
            .stage_totp_in(&auth, "Aster", "alice"))
        .expect_err("clock out of range");
        assert!(matches!(error, MfaStoreError::Clock), "{error:?}");
    }
    assert!(
        !store
            .status(AccountId::new(11))
            .await
            .expect("status")
            .totp_enrollment_staged
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Labels are checked before anything is read or written.
pub(super) async fn invalid_labels_write_nothing(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let long = "x".repeat(256);
    for (issuer, label, field, problem) in [
        ("", "alice", MfaField::Issuer, MfaFieldProblem::Empty),
        ("Aster", "", MfaField::AccountLabel, MfaFieldProblem::Empty),
        (
            "Ast:er",
            "alice",
            MfaField::Issuer,
            MfaFieldProblem::ContainsColon,
        ),
        (
            "Aster",
            "al:ice",
            MfaField::AccountLabel,
            MfaFieldProblem::ContainsColon,
        ),
        (
            long.as_str(),
            "alice",
            MfaField::Issuer,
            MfaFieldProblem::TooLong { max_bytes: 255 },
        ),
    ] {
        let error = committed!(&db, ALICE, |auth| store.stage_totp_in(&auth, issuer, label))
            .expect_err("invalid label");
        assert!(
            matches!(&error, MfaStoreError::InvalidEntry { field: f, problem: p } if *f == field && *p == problem),
            "{error:?}"
        );
    }
    assert!(
        !store
            .status(ALICE)
            .await
            .expect("status")
            .totp_enrollment_staged
    );
    assert_eq!(
        count_rows(&db, TOTP_TABLE, ALICE).await,
        0,
        "no factor row a later enrolment could reuse"
    );
    in_txn!(&db, ALICE, |auth| store.stage_totp_in(
        &auth,
        &"x".repeat(255),
        "alice"
    ))
    .expect("255 bytes is allowed");
    db.close().await.expect("close");
    database.cleanup().await;
}
