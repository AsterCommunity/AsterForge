//! Races with the product's own writes (`PostgreSQL` and `MySQL`).

use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
use database_support::independent_connections;

use super::*;

/// An account whose address changes between the worker's lookup and its lock gets nothing: the
/// product's transaction holds the account row and has changed its address; the worker found the
/// account by the old address (its read does not wait) and waits for the lock (seen in the
/// lock-wait view); once the change commits, it finds the account no longer named so. No mail,
/// no slot.
pub(super) async fn an_account_renamed_meanwhile_gets_nothing(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "assumed", "active").await;
    let mut connections = independent_connections(&database, 2).await;
    let worker_db = connections.pop().expect("worker");
    let holder = connections.pop().expect("holder");
    // The flows on the worker's own connection, so the lock-wait view can name its session.
    let ready = ready_on(&worker_db, &world.clock).await;
    let (flows, worker) = AccountFlows::new(
        flow_stores(&ready, &worker_db, &world.second_factors),
        world.credentials.clone(),
        world.hooks.clone(),
        policy(PasswordSignIn::Enabled),
        world.mail_wakeup.clone(),
        world.tasks.clone(),
    );
    let session = Session::of(&worker_db).await.unwrap().expect("not SQLite");
    let holding = aster_forge_db::transaction::begin_write(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET email = 'moved@example.com' WHERE id = 1"
        ))
        .await
        .expect("change the address");
    let mut running = start(worker);
    flows
        .request_password_reset("user1@example.com", &REQUEST, "request")
        .expect("queued");
    wait_for_lock_waiter(
        &world.db,
        &[session],
        &mut running.task,
        "the delivery waits",
    )
    .await;
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("commit the change");
    running.drain().await;
    assert_eq!(
        world.mails().await,
        [],
        "no longer named so: nothing mailed"
    );
    assert_eq!(world.reset_slots(1).await, 0, "and no allowance taken");
    holder.close().await.expect("close");
    worker_db.close().await.expect("close");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A profile hook that waits on the database (the product's profile row, held by another
/// transaction) is cut at the deadline on the server: the statement is cancelled, so the account's
/// row is free while the other transaction still holds the profile, not once it lets go. Nothing is
/// mailed and no allowance is taken.
pub(super) async fn a_profile_wait_is_cancelled_at_the_deadline(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "assumed", "active").await;
    for sql in [
        "CREATE TABLE product_profiles (id BIGINT NOT NULL PRIMARY KEY)",
        "INSERT INTO product_profiles (id) VALUES (1)",
    ] {
        world.db.execute_sql(sql).await.expect(sql);
    }
    world.hooks.0.profile_row_lock.store(true, Ordering::SeqCst);
    let mut connections = independent_connections(&database, 2).await;
    let probe = connections.pop().expect("probe");
    let holder = connections.pop().expect("holder");
    let holding = aster_forge_db::transaction::begin_write(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql("SELECT id FROM product_profiles WHERE id = 1 FOR UPDATE")
        .await
        .expect("hold the profile");
    let (flows, worker) = world.flows_with(
        policy(PasswordSignIn::Enabled).with_delivery_deadline(DeliveryDeadline::secs::<1>()),
    );
    let running = start(worker);
    let started = std::time::Instant::now();
    flows
        .request_password_reset("user1@example.com", &REQUEST, "request")
        .expect("queued");
    running.drain().await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "cut at the deadline by the cancel, not by the grace period: {:?}",
        started.elapsed()
    );
    let probing = aster_forge_db::transaction::begin_write(&probe)
        .await
        .expect("begin");
    probing
        .execute_sql(&format!(
            "SELECT id FROM {ACCOUNTS_TABLE} WHERE id = 1 FOR UPDATE NOWAIT"
        ))
        .await
        .expect("the account is free while the profile is still held");
    aster_forge_db::transaction::rollback(probing)
        .await
        .expect("rollback");
    aster_forge_db::transaction::rollback(holding)
        .await
        .expect("rollback");
    assert_eq!(world.mails().await, []);
    assert_eq!(world.reset_slots(1).await, 0, "no allowance taken");
    for connection in [probe, holder] {
        connection.close().await.expect("close");
    }
    world.db.close().await.expect("close");
    database.cleanup().await;
}
