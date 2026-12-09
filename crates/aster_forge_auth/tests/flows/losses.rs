//! What is lost, and what it costs: nothing written, no allowance taken.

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
    assert_eq!(world.hooks.mails(), []);
    assert_eq!(world.hooks.audits(), []);
    assert_eq!(
        world.reset_slots(1).await,
        0,
        "a dropped request takes no allowance"
    );
    // Asked again once the product works: mailed, as a new link (the dropped one left none).
    world.hooks.0.failing_mails.store(0, Ordering::SeqCst);
    deliver(&world, &[(MailFlow::PasswordReset, "user1@example.com")]).await;
    let mails = world.hooks.mails();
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
        .hooks
        .mails()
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

/// A mail hook that fails once, retryably, is retried with the whole transaction: one mail and
/// one audit row, not two.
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
    // The hooks record in memory, after the failure point: these count the hook calls only.
    assert_eq!(world.hooks.mails().len(), 1, "one mail handed over");
    assert_eq!(world.hooks.audits().len(), 1, "one audit call");
    assert_eq!(
        world.reset_slots(1).await,
        1,
        "one slot: the failed attempt's slot and link rolled back"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A worker whose future is dropped while a delivery has written its slot and link but not
/// committed: the delivery rolls back (no slot, no mail), and requests are refused from then on.
pub(super) async fn a_dropped_worker_rolls_its_delivery_back(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "assumed", "active").await;
    let gate = Arc::new(Semaphore::new(0));
    *world.hooks.0.mail_gate.lock().expect("gate") = Some(gate.clone());
    let (flows, worker) = world.flows();
    let running = start(worker);
    flows
        .request_password_reset("user1@example.com", "request")
        .expect("queued");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while world.hooks.0.mails_entered.load(Ordering::SeqCst) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the delivery did not reach the mail"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    running.task.abort();
    assert!(running.task.await.expect_err("aborted").is_cancelled());
    gate.add_permits(10);
    assert_eq!(
        flows.request_password_reset("user1@example.com", "request"),
        Err(RequestRefused::WorkerStopped),
        "refused once the worker is gone"
    );
    // The aborted delivery's transaction is gone with its task; its writes with it.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(world.hooks.mails(), []);
    assert_eq!(world.reset_slots(1).await, 0, "the slot rolled back");
    world.db.close().await.expect("close");
    database.cleanup().await;
}
