//! Expired-flow deletion and value limits.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// `delete_expired` deletes at most `limit` expired flows, login flows first, and never a live
/// one.
pub(super) async fn delete_expired_honours_the_limit(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (_, store) = stores(&db, clock.clone()).await;
    for index in 0..3 {
        let (state, binding) = (StateHash::of(&format!("old-{index}")), browser());
        start(&db, &store, new_login(&state, &binding))
            .await
            .expect("start");
    }
    pending_flow(&db, &store, "old-pending").await;
    clock.set(T0 + i64::from(PENDING_TTL));
    let (state, binding) = (StateHash::of("live"), browser());
    start(&db, &store, new_login(&state, &binding))
        .await
        .expect("live login");
    pending_flow(&db, &store, "live-pending").await;
    // Expired: the 3 old logins, the old pending flow and the login it was made from.
    let two = NonZeroU32::new(2).expect("limit");
    assert_eq!(store.delete_expired(two).await.expect("delete"), 2);
    assert_eq!(count(&db, LOGIN_TABLE).await, 4);
    assert_eq!(
        store.delete_expired(NonZeroU32::MAX).await.expect("delete"),
        3
    );
    assert_eq!(count(&db, LOGIN_TABLE).await, 2, "the live logins stay");
    assert_eq!(
        count(&db, PENDING_TABLE).await,
        1,
        "the live pending flow stays"
    );
    assert_eq!(
        store
            .delete_expired(NonZeroU32::MAX)
            .await
            .expect("nothing left"),
        0
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A failure reading the pending table keeps the login flows the same call already deleted: the
/// pending table is gone, the call fails, and the expired login flows are deleted anyway.
pub(super) async fn a_failed_pending_read_keeps_the_login_cleanup(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (_, store) = stores(&db, clock.clone()).await;
    for index in 0..2 {
        let (state, binding) = (StateHash::of(&format!("stale-{index}")), browser());
        start(&db, &store, new_login(&state, &binding))
            .await
            .expect("start");
    }
    db.execute_sql(&format!("DROP TABLE {PENDING_TABLE}"))
        .await
        .expect("the pending table becomes unreadable");
    clock.set(T0 + i64::from(LOGIN_TTL));
    assert!(matches!(
        store.delete_expired(NonZeroU32::MAX).await,
        Err(ExternalAuthStoreError::Database(_))
    ));
    assert_eq!(count(&db, LOGIN_TABLE).await, 0, "the login cleanup stays");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Values a column cannot hold are refused before any write, and a zero lifetime is refused; an
/// expiry at the last storable second is accepted, and a clock before the epoch fails.
pub(super) async fn values_are_refused_before_writing(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (_, store) = stores(&db, clock.clone()).await;
    let (state, binding) = (StateHash::of("refused"), browser());
    let long_nonce = "n".repeat(513);
    let long_uri = format!("https://{}", "u".repeat(2041));
    for (flow, field, problem) in [
        (
            NewLoginFlow {
                nonce: Some(&long_nonce),
                ..new_login(&state, &binding)
            },
            ExternalAuthField::Nonce,
            ExternalAuthFieldProblem::TooLong { max_bytes: 512 },
        ),
        (
            NewLoginFlow {
                redirect_uri: &long_uri,
                ..new_login(&state, &binding)
            },
            ExternalAuthField::RedirectUri,
            ExternalAuthFieldProblem::TooLong { max_bytes: 2048 },
        ),
        (
            NewLoginFlow {
                return_path: "",
                ..new_login(&state, &binding)
            },
            ExternalAuthField::ReturnPath,
            ExternalAuthFieldProblem::Empty,
        ),
    ] {
        let error = start(&db, &store, flow).await.expect_err("refused");
        assert!(
            matches!(error, ExternalAuthStoreError::InvalidEntry { field: f, problem: p } if f == field && p == problem),
            "{error}"
        );
    }
    assert!(matches!(
        FlowLifetime::from_secs(0),
        Err(ExternalAuthStoreError::InvalidEntry {
            field: ExternalAuthField::Lifetime,
            problem: ExternalAuthFieldProblem::NotPositive
        })
    ));
    // The last storable second as the expiry is accepted.
    let edge = StateHash::of("edge");
    clock.set(253_402_300_799 - i64::from(LOGIN_TTL));
    assert_eq!(
        start(&db, &store, new_login(&edge, &binding))
            .await
            .expect("expires at the last storable second"),
        at(253_402_300_799)
    );
    clock.set(-1);
    assert!(matches!(
        start(&db, &store, new_login(&state, &binding)).await,
        Err(ExternalAuthStoreError::AfterInsert(StampError::Clock(
            TimestampProblem::BeforeUnixEpoch
        )))
    ));
    assert_eq!(
        count(&db, LOGIN_TABLE).await,
        1,
        "only the edge flow was written"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// An expiry past `LATEST_STORABLE` is found only after the insert (the clock is read after
/// it), so it is [`ExternalAuthStoreError::AfterInsert`], never `InvalidEntry` (which promises
/// nothing was written) or `Clock` (a locked read that wrote nothing). Through a transaction boundary the insert rolls back, for login and pending
/// flows alike; a caller that swallows the error and commits keeps a row dated at the epoch,
/// which no step takes and the cleanup removes.
pub(super) async fn an_expiry_past_the_stored_range_fails_after_the_insert(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (_, store) = stores(&db, clock.clone()).await;
    let binding = browser();
    let origin = consumed_origin(&db, &store, "late-origin").await;
    let (logins, pendings) = (
        count(&db, LOGIN_TABLE).await,
        count(&db, PENDING_TABLE).await,
    );
    // One second past the last start whose expiry is storable: the clock reading itself is
    // storable, `now + lifetime` is not.
    clock.set(253_402_300_799 - i64::from(LOGIN_TTL) + 1);
    let late = StateHash::of("late");
    let error = start(&db, &store, new_login(&late, &binding))
        .await
        .expect_err("login expiry past the stored range");
    assert!(
        matches!(
            error,
            ExternalAuthStoreError::AfterInsert(StampError::Clock(TimestampProblem::AfterYear9999))
        ),
        "{error}"
    );
    clock.set(253_402_300_799 - i64::from(PENDING_TTL) + 1);
    let error = insert_pending(&db, &store, &origin, &FlowHash::of("late"), Then::Commit)
        .await
        .expect_err("pending expiry past the stored range");
    assert!(
        matches!(
            error,
            ExternalAuthStoreError::AfterInsert(StampError::Clock(TimestampProblem::AfterYear9999))
        ),
        "{error}"
    );
    assert_eq!(
        count(&db, LOGIN_TABLE).await,
        logins,
        "the login insert rolled back"
    );
    assert_eq!(
        count(&db, PENDING_TABLE).await,
        pendings,
        "the pending insert rolled back"
    );
    // A caller that ignores the error and commits anyway.
    clock.set(253_402_300_799 - i64::from(LOGIN_TTL) + 1);
    let swallowed: Outcome<()> = with_transaction(&AuthConnection::new(&db), async |auth| {
        let flow_stage = auth.advance::<Flow>();
        let inserted = store
            .insert_login_in(&flow_stage, new_login(&late, &binding), ttl(LOGIN_TTL))
            .await;
        assert!(
            matches!(inserted, Err(ExternalAuthStoreError::AfterInsert(_))),
            "{inserted:?}"
        );
        Ok(())
    })
    .await;
    swallowed.expect("committed anyway");
    let row = login_flow::Entity::find_by_id(late.as_str().to_owned())
        .one(&db)
        .await
        .expect("read")
        .expect("the committed row");
    assert_eq!(
        (row.created_at, row.expires_at),
        (DateTime::UNIX_EPOCH, DateTime::UNIX_EPOCH),
        "unstamped"
    );
    clock.set(T0);
    assert!(
        consume_login(&db, &store, &late, &binding)
            .await
            .expect("consume")
            .is_none(),
        "already expired"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

aster_forge_config::define_config_registry! {
    static REGISTRY: ConfigRegistry<Product> = [Upkeep];
}

aster_forge_config::define_config_group! {
    group Upkeep: ConfigGroup<Product>;
    const INTERVAL: aster_forge_tasks::UpkeepInterval = (
        "upkeep_interval_secs",
        aster_forge_tasks::UpkeepInterval::secs::<3600>
    );
}

/// The external sign-in's upkeep (#706) runs the expired-flow deletion: an expired login flow
/// goes, a live one stays, and the run reports what it deleted, then nothing.
pub(super) async fn the_external_upkeep_deletes_expired_flows(backend: Backend) {
    use aster_forge_tasks::{ScheduledRunOutcome, UpkeepSettings};

    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (_, store) = stores(&db, clock.clone()).await;
    let (state, binding) = (StateHash::of("old"), browser());
    start(&db, &store, new_login(&state, &binding))
        .await
        .expect("old login");
    clock.set(T0 + i64::from(PENDING_TTL));
    let (state, binding) = (StateHash::of("live"), browser());
    start(&db, &store, new_login(&state, &binding))
        .await
        .expect("live login");

    let ready = crate::testing::migrate(&db, clock.clone())
        .await
        .expect("migrate");
    let external =
        crate::external::sign_in::ExternalStores::connect(&ready).expect("external stores");
    let config: Arc<aster_forge_config::system::SyncRuntimeConfig<Product>> =
        aster_forge_config::system::SyncRuntimeConfig::load_at_startup(Vec::new()).into_config();
    let upkeep = external.upkeep(&UpkeepSettings::new(config, &INTERVAL));
    assert_eq!(
        upkeep.name.as_str(),
        "com.astercosm.forge.auth.external.upkeep"
    );
    assert_eq!(
        (upkeep.run)().await,
        ScheduledRunOutcome::Worked {
            summary: "deleted 1 expired external sign-in flows".to_owned()
        }
    );
    assert_eq!(count(&db, LOGIN_TABLE).await, 1, "the live login stays");
    assert_eq!((upkeep.run)().await, ScheduledRunOutcome::Idle);
    db.close().await.expect("close");
    database.cleanup().await;
}
