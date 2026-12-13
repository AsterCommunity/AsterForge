//! Allowances of several windows: `count` takes per `period` in each, all or nothing across
//! windows and subjects, windows shared by period, counts changed in configuration, clearing,
//! pairs, the cleanup of free slots, and the clock read after the last slot's lock.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// The slots `subject` has used for `purpose`, as `(period, slot, free again at)` in seconds.
async fn used(
    store: &CooldownStore,
    purpose: &VerificationPurpose,
    subject: CooldownSubject<'_>,
) -> Vec<(u32, u16, i64)> {
    store
        .slots(purpose, subject)
        .await
        .expect("slots")
        .iter()
        .map(|slot| (slot.period_secs, slot.slot, slot.available_at.timestamp()))
        .collect()
}

fn used_up(secs: u64) -> AllowanceDecision {
    AllowanceDecision::UsedUp {
        retry_after: Duration::from_secs(secs),
    }
}

/// A window of three an hour admits three takes, refuses the fourth until the earliest slot is
/// free again (exactly an hour after it was taken), and then admits one more.
pub(super) async fn a_window_admits_its_count_per_period(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let alice = address("alice@example.com");
    let subjects = [CooldownSubject::Address(&alice)];
    let three = allowance(&[(3, 3600)]);
    for offset in [0, 10, 20] {
        clock.set(T0 + offset);
        assert_eq!(
            take(&db, &store, &RESET, &subjects, &three).await,
            AllowanceDecision::Taken,
            "take at +{offset}: a free slot is left, and it is the one taken"
        );
    }
    clock.set(T0 + 30);
    assert_eq!(
        take(&db, &store, &RESET, &subjects, &three).await,
        used_up(3570),
        "the count bounds the takes: the fourth waits for the earliest slot"
    );
    clock.set(T0 + 3599);
    assert_eq!(
        take(&db, &store, &RESET, &subjects, &three).await,
        used_up(1)
    );
    clock.set(T0 + 3600);
    assert_eq!(
        take(&db, &store, &RESET, &subjects, &three).await,
        AllowanceDecision::Taken,
        "the earliest slot is free again"
    );
    assert_eq!(
        used(&store, &RESET, subjects[0]).await,
        [
            (3600, 0, T0 + 7200),
            (3600, 1, T0 + 3610),
            (3600, 2, T0 + 3620)
        ],
        "the earliest slot was taken again"
    );
    assert_eq!(
        take(&db, &store, &RESET, &subjects, &three).await,
        used_up(10)
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// One a minute and four an hour: a take needs a free slot in both. A refusal by either
/// window moves no slot of the other.
pub(super) async fn every_window_needs_a_free_slot(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let alice = address("alice@example.com");
    let subjects = [CooldownSubject::Address(&alice)];
    let limits = allowance(&[(1, 60), (4, 3600)]);
    assert_eq!(
        take(&db, &store, &RESET, &subjects, &limits).await,
        AllowanceDecision::Taken
    );
    clock.set(T0 + 30);
    let before = used(&store, &RESET, subjects[0]).await;
    assert_eq!(
        take(&db, &store, &RESET, &subjects, &limits).await,
        used_up(30),
        "the minute is used up"
    );
    assert_eq!(
        used(&store, &RESET, subjects[0]).await,
        before,
        "the refusal took no slot of the hour"
    );
    for minute in 1..=3 {
        clock.set(T0 + 60 * minute);
        assert_eq!(
            take(&db, &store, &RESET, &subjects, &limits).await,
            AllowanceDecision::Taken
        );
    }
    clock.set(T0 + 240);
    let before = used(&store, &RESET, subjects[0]).await;
    assert_eq!(
        take(&db, &store, &RESET, &subjects, &limits).await,
        used_up(3360),
        "the hour is used up, the minute is not"
    );
    assert_eq!(
        used(&store, &RESET, subjects[0]).await,
        before,
        "the refusal took no slot of the minute"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A take for two subjects needs a free slot for both: when one is used up, the other's slots
/// stay free.
pub(super) async fn every_subject_needs_a_free_slot(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let (alice, bob) = (address("alice@example.com"), address("bob@example.com"));
    let one = allowance(&[(1, 60)]);
    assert_eq!(
        take(
            &db,
            &store,
            &RESET,
            &[CooldownSubject::Address(&alice)],
            &one
        )
        .await,
        AllowanceDecision::Taken
    );
    clock.set(T0 + 20);
    let both = [
        CooldownSubject::Address(&bob),
        CooldownSubject::Address(&alice),
    ];
    assert_eq!(take(&db, &store, &RESET, &both, &one).await, used_up(40));
    assert_eq!(
        used(&store, &RESET, CooldownSubject::Address(&bob)).await,
        [],
        "the refusal took nothing for the other subject"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Windows are named by their period: "a new link" (one a minute, four an hour) and "the same
/// link again" (one a minute, four a day) share the minute's slot and keep their own others.
pub(super) async fn windows_of_one_period_share_their_slots(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let alice = address("alice@example.com");
    let subjects = [CooldownSubject::Address(&alice)];
    let new = allowance(&[(1, 60), (4, 3600)]);
    let repeat = allowance(&[(1, 60), (4, 86_400)]);
    assert_eq!(
        take(&db, &store, &RESET, &subjects, &new).await,
        AllowanceDecision::Taken
    );
    clock.set(T0 + 10);
    assert_eq!(
        take(&db, &store, &RESET, &subjects, &repeat).await,
        used_up(50),
        "the minute is shared"
    );
    clock.set(T0 + 60);
    assert_eq!(
        take(&db, &store, &RESET, &subjects, &repeat).await,
        AllowanceDecision::Taken
    );
    assert_eq!(
        used(&store, &RESET, subjects[0]).await,
        [
            (60, 0, T0 + 120),
            (3600, 0, T0 + 3600),
            (86_400, 0, T0 + 86_460)
        ],
        "one minute slot, and a slot of each of the others"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Lowering a window's count leaves its higher slots unused; raising it adds free slots.
pub(super) async fn a_changed_count_keeps_the_taken_slots(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let alice = address("alice@example.com");
    let subjects = [CooldownSubject::Address(&alice)];
    let two = allowance(&[(2, 3600)]);
    for _ in 0..2 {
        assert_eq!(
            take(&db, &store, &RESET, &subjects, &two).await,
            AllowanceDecision::Taken
        );
    }
    clock.set(T0 + 10);
    assert_eq!(
        take(&db, &store, &RESET, &subjects, &allowance(&[(1, 3600)])).await,
        used_up(3590),
        "lowered to one: the first slot is taken"
    );
    assert_eq!(
        take(&db, &store, &RESET, &subjects, &allowance(&[(3, 3600)])).await,
        AllowanceDecision::Taken,
        "raised to three: a third slot is free"
    );
    assert_eq!(
        take(&db, &store, &RESET, &subjects, &allowance(&[(3, 3600)])).await,
        used_up(3590)
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Clearing frees every slot of the purpose for its subjects, and only those: the next take
/// succeeds at once. An account subject, alone or in a pair, needs its account held.
pub(super) async fn clearing_frees_a_purpose_for_its_subjects(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let alice = account_subject(&db, ALICE).await;
    let other = address("other@example.com");
    let limits = allowance(&[(1, 60), (2, 3600)]);
    let account = [CooldownSubject::Subject(&alice)];
    let address_only = [CooldownSubject::Address(&other)];
    for subjects in [&account[..], &address_only[..]] {
        assert_eq!(
            take_holding(&db, &store, Some(ALICE), &RESET, subjects, &limits)
                .await
                .expect("take"),
            AllowanceDecision::Taken
        );
    }
    assert_eq!(
        take_holding(&db, &store, Some(ALICE), &EMAIL_CHANGE, &account, &limits)
            .await
            .expect("take"),
        AllowanceDecision::Taken
    );
    let clear = async |holder: AccountId, subjects: &[CooldownSubject<'_>]| {
        let accounts = accounts_of(&db).await;
        with_transaction(&AuthConnection::new(&db), async |auth| {
            let held = hold(&accounts, auth, holder).await.advance::<Cooldown>();
            store.clear_in(held.auth(), &RESET, subjects).await
        })
        .await
    };
    assert!(matches!(
        clear(BOB, &account).await,
        Err(CooldownStoreError::AccountNotHeld)
    ));
    let pair = [CooldownSubject::Pair(&alice, &other)];
    assert!(
        matches!(
            clear(BOB, &pair).await,
            Err(CooldownStoreError::AccountNotHeld)
        ),
        "a pair needs its account held"
    );
    assert_eq!(
        clear(ALICE, &account).await.expect("clear"),
        3,
        "every slot row of the account, and only those"
    );
    assert_eq!(
        take_holding(&db, &store, Some(ALICE), &RESET, &account, &limits)
            .await
            .expect("take"),
        AllowanceDecision::Taken,
        "free again at once"
    );
    assert_eq!(
        take(&db, &store, &RESET, &address_only, &limits).await,
        used_up(60),
        "another subject keeps its slots"
    );
    assert_eq!(
        take_holding(&db, &store, Some(ALICE), &EMAIL_CHANGE, &account, &limits)
            .await
            .expect("take"),
        used_up(60),
        "another purpose keeps its slots"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A pair limits one requester's mail to one address: three a day to the same address, while
/// another address, or another requester, has its own; the requester's account must be held.
pub(super) async fn pairs_limit_one_requester_to_one_address(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let (alice, bob) = (
        account_subject(&db, ALICE).await,
        account_subject(&db, BOB).await,
    );
    let (target, other) = (address("x@example.com"), address("y@example.com"));
    let daily = allowance(&[(3, 86_400)]);
    let pair = [CooldownSubject::Pair(&alice, &target)];
    for _ in 0..3 {
        assert_eq!(
            take_holding(&db, &store, Some(ALICE), &EMAIL_CHANGE, &pair, &daily)
                .await
                .expect("take"),
            AllowanceDecision::Taken
        );
    }
    assert_eq!(
        take_holding(&db, &store, Some(ALICE), &EMAIL_CHANGE, &pair, &daily)
            .await
            .expect("take"),
        used_up(86_400)
    );
    assert_eq!(
        take_holding(
            &db,
            &store,
            Some(ALICE),
            &EMAIL_CHANGE,
            &[CooldownSubject::Pair(&alice, &other)],
            &daily
        )
        .await
        .expect("take"),
        AllowanceDecision::Taken,
        "another address"
    );
    assert_eq!(
        take_holding(
            &db,
            &store,
            Some(BOB),
            &EMAIL_CHANGE,
            &[CooldownSubject::Pair(&bob, &target)],
            &daily
        )
        .await
        .expect("take"),
        AllowanceDecision::Taken,
        "another requester"
    );
    assert!(matches!(
        take_holding(&db, &store, Some(BOB), &EMAIL_CHANGE, &pair, &daily).await,
        Err(CooldownStoreError::AccountNotHeld)
    ));
    assert_eq!(
        used(&store, &EMAIL_CHANGE, CooldownSubject::Address(&target)).await,
        [],
        "a pair is not its address"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The upkeep deletes slot rows that are free again (taken slots whose period passed, and the
/// free placeholders a take leaves), so the table keeps only the slots still taken.
pub(super) async fn the_upkeep_deletes_free_slots(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let alice = address("alice@example.com");
    let subjects = [CooldownSubject::Address(&alice)];
    let limits = allowance(&[(1, 60), (3, 3600)]);
    assert_eq!(
        take(&db, &store, &RESET, &subjects, &limits).await,
        AllowanceDecision::Taken
    );
    let limit = NonZeroU32::new(100).expect("limit");
    assert_eq!(
        row_count(&db).await,
        4,
        "two taken slots and two free placeholders"
    );
    assert_eq!(
        store.delete_expired(limit).await.expect("delete"),
        2,
        "the free placeholders are deleted"
    );
    assert_eq!(row_count(&db).await, 2, "the placeholders went");
    clock.set(T0 + 60);
    assert_eq!(store.delete_expired(limit).await.expect("delete"), 1);
    assert_eq!(
        used(&store, &RESET, subjects[0]).await,
        [(3600, 0, T0 + 3600)],
        "the minute's slot went, the hour's stays"
    );
    clock.set(T0 + 3600);
    assert_eq!(store.delete_expired(limit).await.expect("delete"), 1);
    assert_eq!(row_count(&db).await, 0);
    assert_eq!(
        take(&db, &store, &RESET, &subjects, &limits).await,
        AllowanceDecision::Taken,
        "a take after the cleanup starts afresh"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// D1 for several slots (`PostgreSQL` and `MySQL`): another transaction holds only the **last**
/// slot of the take's lock order `FOR UPDATE`. The take locks the earlier slots, waits for the
/// last one (seen in the lock-wait view), and reads the clock only then: no read while the lock
/// is held (`t0 + 30`, when the minute is still used up), and it decides at `t0 + 67`.
#[cfg(feature = "database-container-tests")]
pub(super) async fn the_clock_is_read_after_the_last_slot_lock(backend: Backend) {
    let (database, db) = backend.open().await;
    let manual = ManualClock::at(T0);
    let store = ready_store(&db, manual.clone()).await;
    let limits = allowance(&[(1, 60), (2, 3600)]);
    let alice = address("alice@example.com");
    assert_eq!(
        take(
            &db,
            &store,
            &RESET,
            &[CooldownSubject::Address(&alice)],
            &limits
        )
        .await,
        AllowanceDecision::Taken
    );
    let mut connections = independent_connections(&database, 2).await;
    let waiter = connections.pop().expect("waiter");
    let holder = connections.pop().expect("holder");
    let holding = aster_forge_db::transaction::begin_write(&holder)
        .await
        .expect("begin");
    // By the whole primary key: `MySQL` would lock every row a scan passes.
    let digest = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            format!("SELECT subject_digest FROM {TABLE} WHERE slot = 1"),
        ))
        .await
        .expect("select")
        .expect("the placeholder of the last slot")
        .try_get_by_index::<String>(0)
        .expect("digest");
    holding
        .execute_sql(&format!(
            "SELECT purpose FROM {TABLE} WHERE subject_digest = '{digest}' AND purpose = '{}' \
             AND period_secs = 3600 AND slot = 1 FOR UPDATE",
            RESET.as_str()
        ))
        .await
        .expect("lock the last slot");
    let clock = Arc::new(LockAwareClock::new(T0 + 30, T0 + 67));
    let task_store = ready_store(&db, clock.clone()).await;
    let session = Session::of(&waiter).await.unwrap().expect("not SQLite");
    let mut taking = tokio::spawn(async move {
        let alice = address("alice@example.com");
        let decision = take_holding(
            &waiter,
            &task_store,
            None,
            &RESET,
            &[CooldownSubject::Address(&alice)],
            &limits,
        )
        .await;
        waiter.close().await.expect("close");
        decision
    });
    wait_for_lock_waiter(&db, &[session], &mut taking, "take waits").await;
    clock.release();
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("release the slot");
    let decision = taking.await.expect("task").expect("take");
    assert_eq!(
        clock.reads_while_held(),
        0,
        "the clock is read after the last slot's lock"
    );
    assert_eq!(decision, AllowanceDecision::Taken, "decided at t0 + 67");
    holder.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}
