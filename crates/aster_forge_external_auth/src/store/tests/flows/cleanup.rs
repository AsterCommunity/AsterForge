//! Stored offers, expired-flow deletion and value limits.

use super::*;

/// An offer of a shape this store does not write (an unknown basis, a confirmed-email offer
/// without an email or with an empty one, a password offer with an email) reads as no offer:
/// fail closed.
pub(super) async fn stored_offers_fail_closed(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (_, store) = stores(&db, clock.clone()).await;
    let (flow, _) = pending_flow(&db, &store, "tampered").await;
    for (basis, email) in [
        ("magic", "NULL"),
        ("confirmed_email", "NULL"),
        ("confirmed_email", "''"),
        ("password", "'owner@example.com'"),
    ] {
        db.execute_sql(&format!(
            "UPDATE {PENDING_TABLE} SET offer_account_id = 7, offer_basis = '{basis}', \
             offer_email = {email} WHERE flow_hash = '{}'",
            flow.as_str()
        ))
        .await
        .expect("tamper");
        assert_eq!(
            lock_pending(&db, &store, &flow, &browser())
                .await
                .expect("live")
                .offer,
            None,
            "{basis} with {email}"
        );
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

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
    let error = insert_pending(&db, &store, &origin, &FlowHash::of("late"), false)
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

/// `delete_account_in` removes the pending flows offered to the held account, consumed or not,
/// and nothing else: not another account's, a flow without an offer, or a login flow.
pub(super) async fn deleting_an_account_removes_the_flows_offered_to_it(backend: Backend) {
    let (database, db) = backend.open().await;
    let (_, store) = stores(&db, SecondsClock::at(T0)).await;
    let binding = browser();
    let bob = AccountId::new(70);
    let confirmed = |account| LinkOffer::ConfirmedEmail {
        account,
        email: "alice@example.com".to_owned(),
    };
    for (token, offered) in [
        ("live", Some(confirmed(ALICE))),
        ("consumed", Some(LinkOffer::Password { account: ALICE })),
        ("other-account", Some(confirmed(bob))),
        ("no-offer", None),
    ] {
        let (flow, _) = pending_flow(&db, &store, token).await;
        if let Some(offered) = offered {
            let recorded = offer(&db, &store, &flow, &binding, offered).await;
            assert!(recorded.expect("offer").is_some(), "{token}");
        }
    }
    let consumed = consume_pending(&db, &store, &FlowHash::of("consumed"), &binding).await;
    assert!(consumed.expect("consume").is_some());
    let logins = row_count(&db, LOGIN_TABLE).await;

    let delete = async |roll_back: bool| {
        with_transaction(&AuthConnection::new(&db), async |auth| {
            let held = auth.account_locked(ALICE).advance::<Flow>();
            let removed = store.delete_account_in(&held).await?;
            if roll_back {
                return Err(ExternalAuthStoreError::Clock);
            }
            Ok(removed)
        })
        .await
    };
    assert!(matches!(
        delete(true).await,
        Err(ExternalAuthStoreError::Clock)
    ));
    assert_eq!(row_count(&db, PENDING_TABLE).await, 4);
    assert_eq!(delete(false).await.expect("delete"), 2);
    assert_eq!(delete(false).await.expect("delete again"), 0);
    assert_eq!(row_count(&db, LOGIN_TABLE).await, logins);
    for (token, live) in [("live", false), ("other-account", true), ("no-offer", true)] {
        let flow = consume_pending(&db, &store, &FlowHash::of(token), &binding).await;
        assert_eq!(flow.expect("consume").is_some(), live, "{token}");
    }
    db.close().await.expect("close");
    database.cleanup().await;
}
