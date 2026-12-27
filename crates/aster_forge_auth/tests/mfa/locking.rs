//! Clock reads after lock waits, factor locks and byte-exact comparisons.
#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// A clock that tells when the budget read it: the confirmation passed the budget and goes on
/// to lock the MFA row.
#[cfg(feature = "database-container-tests")]
struct AdmittedSignal {
    clock: Arc<TestClock>,
    admitted: Arc<tokio::sync::Notify>,
}

#[cfg(feature = "database-container-tests")]
impl TimeSource for AdmittedSignal {
    #[expect(
        clippy::disallowed_methods,
        reason = "a test time source that delegates to ManualClock"
    )]
    fn now(&self) -> DateTime<Utc> {
        self.admitted.notify_one();
        TimeSource::now(&*self.clock)
    }
}

/// D1: `confirm_totp_in` reads the clock after `lock_factor`. A confirmation that waits for the MFA
/// row lock while the enrolment expires (second 299 → 300 after staging) is `Rejected`; without a
/// wait, 299 s is `Accepted` (`enrolment_expires_exactly_at_300_seconds`). The clock itself tells
/// the two sides of the lock apart (`LockAwareClock`), so a store that read it before the lock
/// reads 299 while the lock is held: it is counted and would accept. It runs on `PostgreSQL` and
/// `MySQL`, where the confirmation waits on the row another transaction holds `FOR UPDATE`, seen in
/// their lock-wait views before the lock is released. Not on `SQLite`: there the order is
/// structural, since every write transaction takes the database's writer lock at `BEGIN IMMEDIATE`
/// (`aster_forge_db::transaction::begin_write`, #255), before the budget, the MFA lock or the clock
/// read can run, and `SQLite` exposes no lock wait a test could observe.
#[cfg(feature = "database-container-tests")]
pub(super) async fn confirmation_reads_the_clock_after_the_lock_wait(backend: Backend) {
    let (database, db) = backend.open().await;
    let staging = TestClock::at(T0);
    let store = ready_store(&db, staging.clone()).await;
    let enrollment = stage(&db, &store, ALICE).await;
    let code = code_at(enrollment.secret_base32(), T0 + 299);

    let mut connections = independent_connections(&database, 2).await;
    let waiter = connections.pop().expect("waiter");
    let session = Session::of(&waiter).await.unwrap().expect("not SQLite");
    let holder = connections.pop().expect("holder");
    let holding = hold_the_factor_lock(&holder).await;
    // 299 s after staging while the lock is held, 300 s once it is released.
    let clock = Arc::new(LockAwareClock::new(T0 + 299, T0 + 300));
    // The account lock reads its own clock: only the MFA store reads the lock-aware one.
    let waiting = Stores {
        accounts: store.accounts.clone(),
        ..ready_store(&db, clock.clone()).await
    };

    let admitted = Arc::new(tokio::sync::Notify::new());
    let limiter = GcraLimiter::new(
        memory(),
        RedisEvictionPolicy::RequireNoEviction,
        Arc::new(AdmittedSignal {
            clock: staging,
            admitted: admitted.clone(),
        }),
    )
    .await
    .expect("checks pass");
    let budget = SecondFactorBudget::new(
        limiter,
        GcraLimitConfig::new(NonZeroU64::MIN, NonZeroU32::new(1_000).expect("burst"))
            .expect("limit"),
        ReverseDns::new("com.example.test.mfa-wait"),
        GcraFallback::Local,
    );
    let mut confirmation = tokio::spawn({
        let (store, waiter) = (waiting, waiter.clone());
        async move {
            enrol!(store, &waiter, ALICE, |held| async {
                let (_held, outcome) = store.confirm_totp_in(held, &budget, &code).await?;
                Ok::<_, MfaStoreError>(outcome)
            })
        }
    });
    tokio::select! {
        () = admitted.notified() => {}
        finished = &mut confirmation => panic!("the confirmation ended before its budget: {finished:?}"),
        () = tokio::time::sleep(Duration::from_secs(30)) => panic!("the confirmation never reached its budget"),
    }
    wait_for_lock_waiter(&db, &[session], &mut confirmation, "confirm waits").await;

    clock.release();
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("release the row");
    let outcome = confirmation.await.expect("task").expect("confirm");
    assert_eq!(
        clock.reads_while_held(),
        0,
        "the clock is not read while the lock is held"
    );
    assert_eq!(
        outcome,
        SecondFactorOutcome::Rejected,
        "the clock is read after the lock wait"
    );
    holder.close().await.expect("close");
    waiter.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// D1 for a first enrolment (#286): with no factor row to lock, the stage inserts an empty one and
/// reads the clock only once that insert holds the row. Another transaction holds an uncommitted
/// insert of the same row; the stage waits for it (seen in the lock-wait view), and its enrolment
/// expires 300 s after the time after the wait. Before #286 the stage found no row, read the clock
/// at once and inserted afterwards, so the wait came after the reading.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_first_enrolment_reads_the_clock_after_its_insert(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = Arc::new(LockAwareClock::new(T0, T0 + 50));
    // The account lock reads its own clock: only the MFA store reads the lock-aware one.
    let store = Stores {
        accounts: ready_store(&db, TestClock::at(T0)).await.accounts,
        ..ready_store(&db, clock.clone()).await
    };
    let mut connections = independent_connections(&database, 2).await;
    let waiter = connections.pop().expect("waiter");
    let session = Session::of(&waiter).await.unwrap().expect("not SQLite");
    let holder = connections.pop().expect("holder");
    let holding = aster_forge_db::transaction::begin_write(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql(&format!(
            "INSERT INTO {TOTP_TABLE} (account_id, updated_at) \
             VALUES ({ALICE}, '1970-01-01 00:00:00')"
        ))
        .await
        .expect("an uncommitted factor row");
    let mut staging = tokio::spawn({
        let (store, waiter) = (store.clone(), waiter.clone());
        async move {
            enrol!(store, &waiter, ALICE, |held| store
                .stage_totp_in(held, "Aster", "alice"))
        }
    });
    wait_for_lock_waiter(&db, &[session], &mut staging, "stage waits").await;
    clock.release();
    aster_forge_db::transaction::rollback(holding)
        .await
        .expect("roll back");
    let enrollment = staging.await.expect("task").expect("stage");
    assert_eq!(
        clock.reads_while_held(),
        0,
        "the clock is not read while the insert waits"
    );
    assert_eq!(
        enrollment.expires_at().timestamp(),
        T0 + 50 + 300,
        "the enrolment is dated after the wait"
    );
    holder.close().await.expect("close");
    waiter.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Recovery codes need the clock, so the first ones lock an empty factor row (#286): it is no
/// TOTP factor or enrolment, for the status or for the removal.
pub(super) async fn recovery_codes_alone_are_no_totp_factor(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let codes = enrol!(store, &db, ALICE, |held| store
        .replace_recovery_codes_in(held, RecoveryCodeCount::new::<2>()))
    .expect("codes");
    assert_eq!(codes.codes().len(), 2);
    assert_eq!(
        store.status(ALICE).await.expect("status"),
        MfaStatus {
            totp_enabled_at: None,
            totp_enrollment_staged: false,
            recovery_codes_remaining: 2
        }
    );
    assert_eq!(
        in_txn!(store, &db, ALICE, |auth| store.delete_account_in(auth)).expect("delete"),
        MfaRemoval {
            totp_factor: false,
            recovery_codes: 2,
            #[cfg(feature = "legacy-recovery-codes")]
            legacy_recovery_codes: 0,
        }
    );
    stage(&db, &store, BOB).await;
    assert_eq!(
        in_txn!(store, &db, BOB, |auth| store.delete_account_in(auth)).expect("delete"),
        MfaRemoval {
            totp_factor: true,
            recovery_codes: 0,
            #[cfg(feature = "legacy-recovery-codes")]
            legacy_recovery_codes: 0,
        },
        "a staged enrolment counts"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Holds ALICE's MFA row lock on `holder`: `FOR UPDATE` in an open transaction.
#[cfg(feature = "database-container-tests")]
async fn hold_the_factor_lock(holder: &DatabaseConnection) -> sea_orm::DatabaseTransaction {
    let txn = aster_forge_db::transaction::begin_write(holder)
        .await
        .expect("begin");
    txn.execute_sql(&format!(
        "SELECT account_id FROM {TOTP_TABLE} WHERE account_id = {ALICE} FOR UPDATE"
    ))
    .await
    .expect("lock the row");
    txn
}

/// The columns MFA compares are byte-exact on every backend (`ddl::binary_key`, which on `MySQL`
/// is `utf8mb4_0900_bin` instead of the case-folding default): recovery-code hashes that differ
/// only in case or a trailing space are distinct rows under the unique index, and the
/// verification's `secret_envelope` and the confirmation's `pending_envelope` fences match only
/// the exact envelope.
pub(super) async fn compared_columns_are_byte_exact(backend: Backend) {
    let (database, db) = backend.open().await;
    let _store = ready_store(&db, TestClock::at(T0)).await;
    let at = "'2026-01-01 00:00:00'";
    for hash in ["abc", "ABC", "abc "] {
        execute(
            &db,
            &format!(
                "INSERT INTO {RECOVERY_TABLE} (account_id, code_hash, used_at, created_at) \
                 VALUES ({ALICE}, '{hash}', NULL, {at})"
            ),
        )
        .await;
    }
    assert_eq!(
        count_rows(&db, RECOVERY_TABLE, ALICE).await,
        3,
        "case and trailing space make distinct hashes"
    );

    execute(
        &db,
        &format!(
            "INSERT INTO {TOTP_TABLE} (account_id, secret_envelope, pending_envelope, updated_at) \
             VALUES ({BOB}, 'Envelope', 'Envelope', {at})"
        ),
    )
    .await;
    for column in ["secret_envelope", "pending_envelope"] {
        for near in ["envelope", "Envelope "] {
            let fenced = db
                .execute_sql(&format!(
                    "UPDATE {TOTP_TABLE} SET last_used_step = 1 \
                     WHERE account_id = {BOB} AND {column} = '{near}'"
                ))
                .await
                .expect("fenced update");
            assert_eq!(
                fenced.rows_affected(),
                0,
                "{column}: {near:?} is another envelope"
            );
        }
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The verification spends a step only of the secret it checked the code against: its
/// conditional update is bound to the envelope read under the lock. A code that matched the old
/// secret, when that secret was replaced between the read and the update, is `Rejected` and
/// spends nothing (an update bound only to the account and step would accept it). Runs on every
/// backend: the verification pauses after matching the code (`mfa_totp.verify.matched`), and the
/// replacement runs in its own transaction, between the two statements.
pub(super) async fn the_spent_step_is_bound_to_the_secret_read(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let budget = ample().await;
    adopt_fixed(&db, &store, ALICE).await;
    let at = T0 + 2 * STEP;
    clock.set(at);
    let code = raw_code_at(FIXED, at);
    let scenario = aster_forge_db::testing::interleave::Scenario::new();
    let matched = scenario.arm("mfa_totp.verify.matched").expect("arm");
    let verifying = scenario.spawn("verify", {
        let (db, store) = (db.clone(), store.clone());
        async move {
            let first = one_factor(&db, &store, ALICE).await;
            with_transaction(&AuthConnection::new(&db), async |auth| {
                let SignInLock::Pending(pending) = store
                    .accounts
                    .lock_first_factor(auth, &first)
                    .await
                    .expect("lock")
                else {
                    panic!("the account may sign in");
                };
                let txn = pending.auth().transaction();
                let replace = async {
                    let paused = matched.reached().await.expect("the code matched");
                    txn.execute_sql(&format!(
                        "UPDATE {TOTP_TABLE} SET secret_envelope = 'replaced' \
                             WHERE account_id = {ALICE}"
                    ))
                    .await
                    .expect("replace the secret");
                    paused.release();
                };
                let (decision, ()) = tokio::join!(
                    store.step(pending, SecondFactorInput::Totp(&code), &budget),
                    replace
                );
                decision.map(|decision| match decision {
                    SignInDecision::Completed(_) => SecondFactorOutcome::Accepted,
                    SignInDecision::Rejected => SecondFactorOutcome::Rejected,
                    other => panic!("{}", other.as_str()),
                })
            })
            .await
        }
    });
    let outcome = verifying.join().await.expect("join").expect("verify");
    assert_eq!(
        outcome,
        SecondFactorOutcome::Rejected,
        "a code of the replaced secret"
    );
    let spent: Option<i64> = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            format!("SELECT last_used_step FROM {TOTP_TABLE} WHERE account_id = {ALICE}"),
        ))
        .await
        .expect("read")
        .expect("one row")
        .try_get_by_index(0)
        .expect("step");
    assert_eq!(spent, None, "no step of the new secret was spent");
    db.close().await.expect("close");
    database.cleanup().await;
}
