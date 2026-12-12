//! Cooldown periods: refusals, retry-after, exact ends, clock steps and rollbacks.

use super::*;

/// The set creates both auth tables, the store connects, and a rerun changes nothing. Without the
/// set the store refuses to connect, naming its table and the domain, and nothing is created.
pub(super) async fn the_set_makes_the_store_ready(backend: Backend) {
    let (database, db) = backend.open().await;
    let ready = run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("no domain");
    let error = CooldownStore::connect(&ready, key()).expect_err("not extended");
    assert_eq!(error.domain(), &VERIFICATION_DOMAIN);
    assert_eq!(error.unverified(), [SchemaGap::Table(TABLE)]);
    assert!(
        error
            .to_string()
            .contains("extend `com.astercosm.forge.auth`'s migrations"),
        "{error}"
    );
    assert!(!has_table(&db, TABLE).await);

    // One clock that does not move, so the rerun's answer does not depend on the run's speed.
    let clock = ManualClock::at(T0);
    let ready = migrate(&db, clock.clone()).await.expect("migrate");
    assert_eq!(
        ready
            .tables()
            .iter()
            .map(aster_forge_db::schema::TableSpec::table)
            .collect::<Vec<_>>(),
        [
            TOKEN_TABLE,
            TABLE,
            aster_forge_auth::ACCOUNTS_TABLE,
            aster_forge_auth::SESSIONS_TABLE,
            aster_forge_auth::PENDING_SIGN_INS_TABLE,
            "aster_forge_auth_username_holds",
            "aster_forge_auth_first_account",
            "aster_forge_auth_invitations"
        ],
        "the account tables, which cooldown tests lock accounts in, come along"
    );
    assert_eq!(<CooldownStore as ForgeStore>::DOMAIN, VERIFICATION_DOMAIN);
    let store = CooldownStore::connect(&ready, key()).expect("store");
    let alice = address("alice@example.com");
    let subjects = [CooldownSubject::Address(&alice)];
    assert_eq!(
        start(&db, &store, &RESET, &subjects, period(60)).await,
        AllowanceDecision::Taken
    );
    let rerun = migrate(&db, clock).await.expect("rerun");
    let store = CooldownStore::connect(&rerun, key()).expect("store again");
    assert_eq!(
        start(&db, &store, &RESET, &subjects, period(60)).await,
        cooling(60),
        "the rerun kept the data"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Started at `t0` with a 60-second period: refused with 59 seconds left at `t0 + 1` and one
/// second left at `t0 + 59`, started again at `t0 + 60`. The refusals did not move the end: the
/// second cooldown ends at `t0 + 120`, not 60 seconds after the last refusal.
pub(super) async fn a_cooldown_refuses_until_the_period_ends(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let alice = address("alice@example.com");
    let subjects = [CooldownSubject::Address(&alice)];
    let decide = async |at: i64| {
        clock.set(at);
        start(&db, &store, &RESET, &subjects, period(60)).await
    };
    assert_eq!(decide(T0).await, AllowanceDecision::Taken);
    assert_eq!(decide(T0).await, cooling(60));
    assert_eq!(decide(T0 + 1).await, cooling(59));
    assert_eq!(decide(T0 + 59).await, cooling(1), "t0 + period - 1");
    assert_eq!(
        decide(T0 + 60).await,
        AllowanceDecision::Taken,
        "t0 + period"
    );
    assert_eq!(decide(T0 + 90).await, cooling(30));
    assert_eq!(
        decide(T0 + 119).await,
        cooling(1),
        "the refusals did not extend it"
    );
    assert_eq!(decide(T0 + 120).await, AllowanceDecision::Taken);
    assert_eq!(row_count(&db).await, 1);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A window is named by its period: a changed period (a configuration change) is another
/// window, whose slots start free, while the old window's taken slot stays until its period
/// ends and counts again for a take that names that period.
pub(super) async fn a_changed_period_is_another_window(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let alice = address("alice@example.com");
    let subjects = [CooldownSubject::Address(&alice)];
    assert_eq!(
        start(&db, &store, &RESET, &subjects, period(600)).await,
        AllowanceDecision::Taken
    );
    clock.set(T0 + 1);
    assert_eq!(
        start(&db, &store, &RESET, &subjects, period(10)).await,
        AllowanceDecision::Taken,
        "another period: another window, free"
    );
    clock.set(T0 + 2);
    assert_eq!(
        start(&db, &store, &RESET, &subjects, period(10)).await,
        cooling(9)
    );
    assert_eq!(
        start(&db, &store, &RESET, &subjects, period(600)).await,
        cooling(598),
        "the old window's slot still counts"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Readings carry microseconds (#219): a cooldown started at `t0 + 0.5 s` refuses one
/// microsecond before `t0 + 60.5 s`, with the wait rounded up to one second, and starts exactly
/// at it.
pub(super) async fn a_cooldown_ends_exactly_at_the_microsecond(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let alice = address("alice@example.com");
    let subjects = [CooldownSubject::Address(&alice)];
    clock.advance_micros(500_000);
    assert_eq!(
        start(&db, &store, &RESET, &subjects, period(60)).await,
        AllowanceDecision::Taken
    );
    clock.advance_micros(59_400_000);
    assert_eq!(
        start(&db, &store, &RESET, &subjects, period(60)).await,
        cooling(1),
        "0.6 s left rounds up"
    );
    clock.advance_micros(599_999);
    assert_eq!(
        start(&db, &store, &RESET, &subjects, period(60)).await,
        cooling(1),
        "one microsecond left"
    );
    clock.advance_micros(1);
    assert_eq!(
        start(&db, &store, &RESET, &subjects, period(60)).await,
        AllowanceDecision::Taken,
        "exactly at the end"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The wall clock steps back an hour after a start (#219): the stored end is now more than the
/// period away, but the refusal still asks for at most the period, and nothing panics or wraps.
/// The cooldown ends when the clock reaches the stored end again.
pub(super) async fn a_clock_stepping_back_waits_at_most_the_period(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let alice = address("alice@example.com");
    let subjects = [CooldownSubject::Address(&alice)];
    assert_eq!(
        start(&db, &store, &RESET, &subjects, period(60)).await,
        AllowanceDecision::Taken
    );
    clock.advance(-3_600);
    assert_eq!(
        start(&db, &store, &RESET, &subjects, period(60)).await,
        cooling(60),
        "an hour behind: clamped to the period"
    );
    clock.set(T0 + 59);
    assert_eq!(
        start(&db, &store, &RESET, &subjects, period(60)).await,
        cooling(1)
    );
    clock.set(T0 + 60);
    assert_eq!(
        start(&db, &store, &RESET, &subjects, period(60)).await,
        AllowanceDecision::Taken
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A start whose transaction rolls back (the send failed) leaves no cooldown.
pub(super) async fn a_rollback_leaves_no_cooldown(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let alice = address("alice@example.com");
    let subjects = [CooldownSubject::Address(&alice)];
    let rolled_back: Result<(), aster_forge_db::DbError> =
        with_transaction(&AuthConnection::new(&db), async |auth| {
            let cooling = auth.advance::<Cooldown>();
            let decision = store
                .try_take_in(&cooling, &RESET, &subjects, &Allowance::one_per(period(60)))
                .await
                .expect("start");
            assert_eq!(decision, AllowanceDecision::Taken);
            Err(DbErr::Custom("the send failed".into()).into())
        })
        .await;
    assert!(rolled_back.is_err());
    assert_eq!(row_count(&db).await, 0);
    assert_eq!(
        start(&db, &store, &RESET, &subjects, period(60)).await,
        AllowanceDecision::Taken
    );
    db.close().await.expect("close");
    database.cleanup().await;
}
