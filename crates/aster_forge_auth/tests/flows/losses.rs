//! What is lost, and what it costs: nothing written, no allowance taken.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]

use aster_forge_logging::test_support::CapturedLogs;

use super::*;

/// A request whose mail keeps failing (a retryable error) runs four times, the first try and
/// three retries, and is dropped: no mail, no audit, no slot taken, no link left behind.
pub(super) async fn a_failing_request_is_dropped_and_takes_nothing(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "assumed", "active").await;
    world
        .hooks
        .0
        .failing_mails
        .store(u32::MAX, Ordering::SeqCst);
    deliver(&world, &[(MailFlow::PasswordReset, "user1@example.com")]).await;
    assert_eq!(
        world.hooks.0.mail_attempts.load(Ordering::SeqCst),
        4,
        "the first try and three retries"
    );
    assert_eq!(world.mails().await, []);
    assert_eq!(world.audits().await, []);
    assert_eq!(
        world.reset_slots(1).await,
        0,
        "a dropped request takes no allowance"
    );
    // Asked again once the product works: mailed, as a new link (the dropped one left none).
    world.hooks.0.failing_mails.store(0, Ordering::SeqCst);
    deliver(&world, &[(MailFlow::PasswordReset, "user1@example.com")]).await;
    let mails = world.mails().await;
    assert_eq!(mails.len(), 1);
    assert!(
        !mails[0].repeat,
        "a new link: the dropped request wrote none"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A request whose hook panics is dropped (its transaction rolls back), and the worker delivers
/// the next one.
pub(super) async fn a_panicking_request_is_dropped_and_the_worker_goes_on(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "assumed", "active").await;
    seed(&world.db, 2, "assumed", "active").await;
    *world.hooks.0.panic_for.lock().expect("panic") = Some(AccountId::new(1));
    deliver(
        &world,
        &[
            (MailFlow::PasswordReset, "user1@example.com"),
            (MailFlow::PasswordReset, "user2@example.com"),
        ],
    )
    .await;
    let mailed: Vec<String> = world
        .mails()
        .await
        .into_iter()
        .map(|sent| sent.to)
        .collect();
    assert_eq!(mailed, ["user2@example.com"], "the worker went on");
    assert_eq!(
        world.reset_slots(1).await,
        0,
        "the panicked request took nothing"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A mail hook that fails once, retryably, is retried with the whole transaction: one outbox row
/// and one audit row, not two.
pub(super) async fn a_request_retried_once_mails_and_audits_once(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "assumed", "active").await;
    world.hooks.0.failing_mails.store(1, Ordering::SeqCst);
    deliver(&world, &[(MailFlow::PasswordReset, "user1@example.com")]).await;
    assert_eq!(
        world.hooks.0.mail_attempts.load(Ordering::SeqCst),
        2,
        "one retry"
    );
    assert_eq!(world.mails().await.len(), 1, "one outbox row");
    assert_eq!(world.audits().await.len(), 1, "one audit row");
    assert_eq!(
        world.reset_slots(1).await,
        1,
        "one slot: the failed attempt's slot and link rolled back"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A worker whose future is dropped while a delivery holds the account's lock: the delivery rolls
/// back (no slot, no mail, the account free again), and requests are refused from then on.
pub(super) async fn a_dropped_worker_rolls_its_delivery_back(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "assumed", "active").await;
    let gate = Arc::new(Semaphore::new(0));
    *world.hooks.0.admission_gate.lock().expect("gate") = Some(gate.clone());
    let (flows, worker) = world.flows();
    let running = start(worker);
    flows
        .request_password_reset("user1@example.com", &REQUEST, "request")
        .expect("queued");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while world.hooks.0.admissions_entered.load(Ordering::SeqCst) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the delivery did not reach the admission"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    running.task.abort();
    assert!(running.task.await.expect_err("aborted").is_cancelled());
    gate.add_permits(10);
    assert_eq!(
        flows.request_password_reset("user1@example.com", &REQUEST, "request"),
        Err(RequestRefused::WorkerStopped),
        "refused once the worker is gone"
    );
    // The aborted delivery's transaction is gone with its task; its writes with it.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(world.mails().await, []);
    assert_eq!(world.reset_slots(1).await, 0, "no slot taken");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A delivery whose audit cannot be composed (an error that is not retryable) rolls back what it
/// wrote before: the outbox row, the link and the slot. Nothing reaches the outbox outside the
/// delivery's transaction.
pub(super) async fn a_failing_audit_rolls_the_mail_back(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "assumed", "active").await;
    world.hooks.0.failing_audits.store(1, Ordering::SeqCst);
    deliver(&world, &[(MailFlow::PasswordReset, "user1@example.com")]).await;
    assert_eq!(
        world.hooks.0.mail_attempts.load(Ordering::SeqCst),
        1,
        "composed once, not retried"
    );
    assert_eq!(world.mails().await, [], "no outbox row");
    assert_eq!(world.audits().await, []);
    assert_eq!(world.links().await, 0, "no link");
    assert_eq!(world.reset_slots(1).await, 0, "no slot");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A mailed link writes its outbox row and its audit row in the delivery's transaction, under
/// one idempotency key of the delivery's own: a link mailed again is a row of its own.
pub(super) async fn a_mailed_link_writes_its_outbox_and_audit_rows(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "assumed", "active").await;
    deliver(&world, &[(MailFlow::PasswordReset, "user1@example.com")]).await;
    world.clock.set(at(T0 + 60));
    deliver(&world, &[(MailFlow::PasswordReset, "user1@example.com")]).await;
    let mails = world.mails().await;
    assert_eq!(
        mails.iter().map(|sent| sent.repeat).collect::<Vec<_>>(),
        [false, true],
        "the link, then mailed again"
    );
    assert_eq!(
        world.audits().await,
        [
            (
                AccountEvent::ResetMailed,
                AccountId::new(1),
                "request".to_owned()
            ),
            (
                AccountEvent::ResetMailed,
                AccountId::new(1),
                "request".to_owned()
            ),
        ],
        "one audit row each, with the request's context"
    );
    let keys = world.delivery_keys().await;
    assert_eq!(keys.len(), 2);
    assert_ne!(keys[0].0, keys[1].0, "a key per delivery");
    for (outbox_key, audit_key) in &keys {
        assert_eq!(outbox_key, audit_key, "the outbox and audit rows share it");
        assert!(outbox_key.starts_with("aster-forge-auth:password_reset:"));
    }
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A product whose audit scope declines the entry (`flow_audit` returns `None`) still gets its
/// link mailed: an outbox row, no audit row, the slot taken.
pub(super) async fn a_declined_audit_still_mails(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "assumed", "active").await;
    world.hooks.0.audit_off.store(true, Ordering::SeqCst);
    deliver(&world, &[(MailFlow::PasswordReset, "user1@example.com")]).await;
    assert_eq!(
        world
            .mails()
            .await
            .into_iter()
            .map(|sent| sent.to)
            .collect::<Vec<_>>(),
        ["user1@example.com"],
        "mailed: the declined audit does not hold the mail back"
    );
    assert_eq!(
        world.audits().await,
        [],
        "no audit row: the scope declined it"
    );
    assert_eq!(world.reset_slots(1).await, 1, "the slot taken");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A product that composes another address and a key of its own (a key derived from the action,
/// as the outbox's general advice goes) still mails the account's address, a row per delivery:
/// Forge sets both.
pub(super) async fn forge_owns_the_key_and_the_recipient(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "assumed", "active").await;
    world.hooks.0.stray_row.store(true, Ordering::SeqCst);
    deliver(&world, &[(MailFlow::PasswordReset, "user1@example.com")]).await;
    world.clock.set(at(T0 + 60));
    deliver(&world, &[(MailFlow::PasswordReset, "user1@example.com")]).await;
    let mails = world.mails().await;
    assert_eq!(
        mails
            .iter()
            .map(|sent| sent.to.as_str())
            .collect::<Vec<_>>(),
        ["user1@example.com", "user1@example.com"],
        "the account's address, twice: the repeat is a mail of its own"
    );
    let keys = world.delivery_keys().await;
    assert_ne!(keys[0].0, keys[1].0, "the delivery's own keys");
    assert!(keys[0].0.starts_with("aster-forge-auth:password_reset:"));
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Forge sets the supersede of a flow's mail too (#149): the product composes `Never`, yet a
/// second reset link to the account supersedes the unsent first one, which is never sent and
/// whose payload (the link) is cleared. Another account's mail of the same flow stays.
pub(super) async fn a_second_reset_supersedes_the_unsent_first(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "assumed", "active").await;
    seed(&world.db, 2, "assumed", "active").await;
    deliver(
        &world,
        &[
            (MailFlow::PasswordReset, "user1@example.com"),
            (MailFlow::PasswordReset, "user2@example.com"),
        ],
    )
    .await;
    world.clock.set(at(T0 + 60));
    deliver(&world, &[(MailFlow::PasswordReset, "user1@example.com")]).await;
    let mails = world.mails().await;
    // The first batch is delivered in either order: compare by recipient, then age.
    let mut rows: Vec<_> = mails
        .iter()
        .enumerate()
        .map(|(age, sent)| (sent.to.as_str(), age, sent.superseded, sent.link.is_empty()))
        .collect();
    rows.sort_by_key(|(to, age, ..)| (*to, *age));
    assert_eq!(
        rows.iter()
            .map(|(to, _, superseded, cleared)| (*to, *superseded, *cleared))
            .collect::<Vec<_>>(),
        [
            ("user1@example.com", true, true),
            ("user1@example.com", false, false),
            ("user2@example.com", false, false),
        ],
        "user1's first mail is superseded and cleared; the newest and user2's stay"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A delivery whose hook waits past its deadline (a product's profile lock that waits
/// on the network, say) is rolled back and dropped, with one WARN naming the stage, and not
/// retried: the account is free again, and no slot, link, outbox row or audit row is left. The
/// next request is delivered (`SQLite`: the deadline is real time).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delivery_past_the_deadline_is_rolled_back() {
    let (database, db) = Backend::Sqlite.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "assumed", "active").await;
    *world.hooks.0.profile_sleep.lock().expect("sleep") = Some(std::time::Duration::from_secs(2));
    let logs = CapturedLogs::new();
    let (flows, worker) = world.flows_with(
        policy(PasswordSignIn::Enabled).with_delivery_deadline(DeliveryDeadline::secs::<1>()),
    );
    let (stop, stopped) = oneshot::channel::<()>();
    let run = worker.run(async move {
        let _ = stopped.await;
    });
    let task = tokio::spawn({
        let logs = logs.clone();
        async move { logs.capture_future(run).await }
    });
    flows
        .request_password_reset("user1@example.com", &REQUEST, "request")
        .expect("queued");
    Running { stop, task }.drain().await;
    let dropped: Vec<_> = logs
        .events()
        .into_iter()
        .filter(|event| {
            event.message
                == "account flow request dropped: its delivery passed the deadline and was rolled \
                    back"
        })
        .collect();
    assert_eq!(dropped.len(), 1, "one WARN");
    assert_eq!(dropped[0].field("stage"), Some("profile"));
    assert_eq!(dropped[0].field("deadline_ms"), Some("1000"));
    assert_eq!(dropped[0].field("flow"), Some("password_reset"));
    assert_eq!(
        world.hooks.0.profile_locks.load(Ordering::SeqCst),
        1,
        "not retried"
    );
    assert_eq!(world.mails().await, []);
    assert_eq!(world.audits().await, []);
    assert_eq!(world.links().await, 0, "no link");
    // Holds the account's lock: the delivery let it go.
    assert_eq!(world.reset_slots(1).await, 0, "no slot");
    *world.hooks.0.profile_sleep.lock().expect("sleep") = None;
    deliver(&world, &[(MailFlow::PasswordReset, "user1@example.com")]).await;
    let mails = world.mails().await;
    assert_eq!(mails.len(), 1, "the next request is delivered");
    assert!(
        !mails[0].repeat,
        "a new link: the dropped delivery left none"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A delivered mail wakes the outbox's consumer once its transaction committed, so the mail goes
/// out now rather than at the consumer's next poll; a request that mails nothing (an unknown
/// address) wakes nobody.
pub(super) async fn a_delivered_mail_wakes_the_outbox_consumer(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "assumed", "active").await;
    let mut consumer = world.mail_wakeup.observe();
    deliver(&world, &[(MailFlow::PasswordReset, "nobody@example.com")]).await;
    assert!(!consumer.take(), "nothing mailed, nobody woken");
    deliver(&world, &[(MailFlow::PasswordReset, "user1@example.com")]).await;
    assert_eq!(world.mails().await.len(), 1, "the mail committed");
    assert!(consumer.take(), "the delivery woke the outbox consumer");
    world.db.close().await.expect("close");
    database.cleanup().await;
}
