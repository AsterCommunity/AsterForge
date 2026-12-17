//! Concurrent consumers and issuers, and the clock read after the row lock.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// What a racing consumer consumes.
#[derive(Clone)]
enum Racing {
    /// A link, from its own find.
    Link(LinkSecret),
    /// An account's code.
    #[cfg(feature = "mfa")]
    Code(String),
}

/// One racing consumer, on its own connection.
async fn race_consume(
    db: DatabaseConnection,
    store: VerificationTokenStore,
    accounts: AccountStore,
    racing: Racing,
) -> Outcome<bool> {
    let found = match &racing {
        Racing::Link(secret) => store.find_link(&RESET, secret).await?,
        #[cfg(feature = "mfa")]
        Racing::Code(_) => None,
    };
    let won = with_transaction(&AuthConnection::new(&db), async |auth| {
        let held = hold(&accounts, auth, ALICE).await.advance::<Token>();
        let token = held.auth();
        match racing {
            Racing::Link(_) => Ok(match found {
                Some(found) => store.consume_link_in(token, found).await?.is_some(),
                None => false,
            }),
            #[cfg(feature = "mfa")]
            Racing::Code(code) => {
                let subject = VerificationSubject::account_of(token)?;
                Ok(matches!(
                    store
                        .consume_account_code_in(token, &EMAIL_CODE, &subject, &code)
                        .await?,
                    CodeVerdict::Accepted(_)
                ))
            }
        }
    })
    .await;
    db.close().await.expect("close");
    won
}

/// Eight consumers of one link, then of one code, each on its own connection after a barrier:
/// exactly one wins, and no contender fails (on `SQLite` they wait for the write lock).
pub(super) async fn concurrent_consumers_have_one_winner(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let link = issue_link(&db, &store, ALICE, &RESET, None).await;
    #[cfg(feature = "mfa")]
    let code = Racing::Code(issue_code(&db, &store, ALICE, 20).await.code().to_owned());
    let races = [
        Racing::Link(link.secret().clone()),
        #[cfg(feature = "mfa")]
        code,
    ];
    let accounts = accounts_of(&db).await;
    for racing in races {
        let barrier = Arc::new(tokio::sync::Barrier::new(8));
        let tasks: Vec<_> = independent_connections(&database, 8)
            .await
            .into_iter()
            .map(|db| {
                let (store, accounts) = (store.clone(), accounts.clone());
                let (barrier, racing) = (barrier.clone(), racing.clone());
                tokio::spawn(async move {
                    barrier.wait().await;
                    race_consume(db, store, accounts, racing).await
                })
            })
            .collect();
        let mut winners = 0;
        for task in tasks {
            if task.await.expect("task").expect("no contender fails") {
                winners += 1;
            }
        }
        assert_eq!(winners, 1, "exactly one winner");
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Eight mails for one purpose and subject, concurrently on their own connections (the row does
/// not exist yet): all complete, with no deadlock, and all give the one live link, issued once.
pub(super) async fn concurrent_issues_all_complete(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let accounts = accounts_of(&db).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let tasks: Vec<_> = independent_connections(&database, 8)
        .await
        .into_iter()
        .map(|db| {
            let (store, accounts, barrier) = (store.clone(), accounts.clone(), barrier.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                let issued = as_account!(&db, &accounts, ALICE, |subject, token| mail_link(
                    &store,
                    token,
                    &RESET,
                    &subject,
                    None,
                    ttl(600)
                ));
                db.close().await.expect("close");
                issued
            })
        })
        .collect();
    let mut issued = Vec::new();
    for task in tasks {
        issued.push(task.await.expect("task").expect("every issue completes"));
    }
    let first = issued.first().expect("eight").secret().expose().to_owned();
    for link in &issued {
        assert_eq!(
            link.secret().expose(),
            first,
            "every mail is the one live link"
        );
        assert!(
            store
                .find_link(&RESET, link.secret())
                .await
                .expect("find")
                .is_some(),
            "and it verifies"
        );
    }
    assert_eq!(
        issued
            .iter()
            .filter(|link| link.mailing() == Mailing::New)
            .count(),
        1,
        "issued once, mailed again seven times"
    );
    assert_eq!(row_count(&db).await, 1);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A mail of a link for `target` in `db`'s own transaction, holding ALICE, reading `store`'s
/// clock: a new link whenever the live one has another target.
async fn issue_task(
    db: DatabaseConnection,
    store: VerificationTokenStore,
    accounts: AccountStore,
    target: VerificationTarget,
) -> Outcome<IssuedLink> {
    let issued = as_account!(&db, &accounts, ALICE, |subject, token| mail_link(
        &store,
        token,
        &RESET,
        &subject,
        Some(&target),
        ttl(600)
    ));
    db.close().await.expect("close");
    issued
}

/// D1 (`PostgreSQL` and `MySQL`): an issue that waited for the row lock records the time after
/// the wait. Another transaction holds the row `FOR UPDATE`; the issue waits for it, seen in the
/// lock-wait view. The clock reads `T0` while the lock is held and `T0 + 7` once it is released
/// (`LockAwareClock`), so the stored times show which side of the lock it was read on, and a read
/// while held is counted. `SQLite` has no row lock to wait on: its write transactions begin
/// `IMMEDIATE`, so a transaction takes the database lock before any read and the clock read after
/// the store's first statement is structurally after every other writer.
#[cfg(feature = "database-container-tests")]
pub(super) async fn the_clock_is_read_after_the_lock(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = ready_store(&db, ManualClock::at(T0)).await;
    issue_link(&db, &store, ALICE, &RESET, None).await;
    let clock = Arc::new(LockAwareClock::new(T0, T0 + 7));
    let waiting = ready_store(&db, clock.clone()).await;
    let accounts = accounts_of(&db).await;
    let mut connections = independent_connections(&database, 2).await;
    let waiter = connections.pop().expect("waiter");
    let holder = connections.pop().expect("holder");
    let holding = aster_forge_db::transaction::begin_write(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql(&format!(
            "SELECT subject FROM {TABLE} WHERE subject = '{}' AND purpose = '{}' FOR UPDATE",
            account_subject(&db, ALICE).await.as_str(),
            RESET.as_str()
        ))
        .await
        .expect("lock the row");
    let session = Session::of(&waiter).await.unwrap().expect("not SQLite");
    let target = VerificationTarget::new("new@example.com").expect("target");
    let mut issue = tokio::spawn(issue_task(waiter, waiting, accounts, target));
    wait_for_lock_waiter(&db, &[session], &mut issue, "issue waits").await;
    clock.release();
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("release the row");
    let issued = issue.await.expect("task").expect("issued");
    // The plan reads once before any token lock (`WaitBound::NoLock`); the issue reads after.
    assert_eq!(
        clock.reads_while_held(),
        1,
        "only the plan reads the clock while the row lock is held elsewhere"
    );
    assert_eq!(issued.mailing(), Mailing::New, "another target: a new link");
    assert_eq!(
        issued.expires_at(),
        at(T0 + 7 + 600),
        "the clock is read after the lock wait"
    );
    let record = confirm_link(&db, &store, &RESET, issued.secret().expose())
        .await
        .expect("the issue is live");
    assert_eq!(record.issued_at, at(T0 + 7));
    holder.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A consumer holding the row (paused after its lock, before deciding) keeps a re-issue waiting:
/// it consumes the issue it found, with that issue's target, and the re-issue that follows is
/// live with its own target. Without the lock the re-issue would commit meanwhile and the
/// consumer's write would spend the new token.
pub(super) async fn a_consumer_holds_the_row_against_a_re_issue(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let old = VerificationTarget::new("old@example.com").expect("target");
    let new = VerificationTarget::new("new@example.com").expect("target");
    let first = issue_link(&db, &store, ALICE, &EMAIL_CHANGE, Some(&old)).await;
    let found = store
        .find_link(&EMAIL_CHANGE, first.secret())
        .await
        .expect("find")
        .expect("live");
    let accounts = accounts_of(&db).await;
    let mut connections = independent_connections(&database, 2).await;
    let scenario = Scenario::new();
    let locked = scenario.arm("verification_tokens.locked").expect("arm");

    let consumer_db = connections.remove(0);
    let (consumer_store, consumer_accounts) = (store.clone(), accounts.clone());
    let consumer = scenario.spawn("consumer", async move {
        let record = as_account!(
            &consumer_db,
            &consumer_accounts,
            ALICE,
            |_subject, token| consumer_store.consume_link_in(token, found)
        );
        consumer_db.close().await.expect("close");
        record
    });
    let consumer_holds = locked.reached().await.expect("the consumer holds the row");

    locked.pass(1);
    let issuer_db = connections.remove(0);
    let issuer_session = Session::of(&issuer_db).await.unwrap();
    let (issuer_store, issuer_target) = (store.clone(), new.clone());
    let issuer = scenario.spawn("issuer", async move {
        let issued = as_account!(&issuer_db, &accounts, ALICE, |subject, token| mail_link(
            &issuer_store,
            token,
            &EMAIL_CHANGE,
            &subject,
            Some(&issuer_target),
            ttl(600)
        ));
        issuer_db.close().await.expect("close");
        issued
    });
    // The re-issue waits for the consumer's lock (`SQLite` has no session to observe).
    let mut issuer = tokio::spawn(issuer.join());
    if let Some(session) = issuer_session {
        wait_for_lock_waiter(&db, &[session], &mut issuer, "re-issue waits").await;
    }
    consumer_holds.release();
    let record = consumer
        .join()
        .await
        .expect("consumer")
        .expect("consume")
        .expect("the consumer consumed the issue it found");
    assert_eq!(record.target.as_ref(), Some(&old));
    assert_eq!(secret_of(&store, &record), first.secret().expose());
    let second = issuer
        .await
        .expect("task")
        .expect("issuer")
        .expect("re-issued");
    let record = confirm_link(&db, &store, &EMAIL_CHANGE, second.secret().expose())
        .await
        .expect("the re-issue is live");
    assert_eq!(record.target.as_ref(), Some(&new));
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A re-issue (a new target, so a new link) that holds the row (paused after its lock) keeps a
/// consumer of the earlier issue waiting; once it commits, the consumer finds the fence moved and consumes nothing, and the
/// re-issued link stays live.
pub(super) async fn a_re_issue_fences_a_waiting_consumer(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let first = issue_link(&db, &store, ALICE, &RESET, None).await;
    let found = store
        .find_link(&RESET, first.secret())
        .await
        .expect("find")
        .expect("live");
    let accounts = accounts_of(&db).await;
    let mut connections = independent_connections(&database, 2).await;
    let scenario = Scenario::new();
    let locked = scenario.arm("verification_tokens.locked").expect("arm");

    let target = VerificationTarget::new("new@example.com").expect("target");
    let issuer = scenario.spawn(
        "issuer",
        issue_task(
            connections.remove(0),
            store.clone(),
            accounts.clone(),
            target,
        ),
    );
    let issuer_holds = locked.reached().await.expect("the issuer holds the row");
    locked.pass(1);
    let consumer_db = connections.remove(0);
    let consumer_session = Session::of(&consumer_db).await.unwrap();
    let consumer_store = store.clone();
    let consumer = scenario.spawn("consumer", async move {
        let record = as_account!(&consumer_db, &accounts, ALICE, |_subject, token| {
            consumer_store.consume_link_in(token, found)
        });
        consumer_db.close().await.expect("close");
        record
    });
    // The consumer waits for the issuer's lock (`SQLite` has no session to observe).
    let mut consumer = tokio::spawn(consumer.join());
    if let Some(session) = consumer_session {
        wait_for_lock_waiter(&db, &[session], &mut consumer, "consumer waits").await;
    }
    issuer_holds.release();
    let second = issuer.join().await.expect("issuer").expect("re-issued");
    assert!(
        consumer
            .await
            .expect("task")
            .expect("consumer")
            .expect("consume")
            .is_none(),
        "the fence refused the superseded issue"
    );
    assert!(
        confirm_link(&db, &store, &RESET, second.secret().expose())
            .await
            .is_some(),
        "the re-issue was not spent"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}
