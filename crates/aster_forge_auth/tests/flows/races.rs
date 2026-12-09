//! Races with the product's own writes (`PostgreSQL` and `MySQL`).

use aster_forge_db::ExecuteSql as _;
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
        flow_stores(&ready),
        world.credentials.clone(),
        world.hooks.clone(),
        policy(PasswordSignIn::Enabled),
    );
    let session = Session::of(&worker_db).await.unwrap().expect("not SQLite");
    let holding = aster_forge_db::transaction::begin(&holder)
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
        .request_password_reset("user1@example.com", "request")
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
        world.hooks.mails(),
        [],
        "no longer named so: nothing mailed"
    );
    assert_eq!(world.reset_slots(1).await, 0, "and no allowance taken");
    holder.close().await.expect("close");
    worker_db.close().await.expect("close");
    world.db.close().await.expect("close");
    database.cleanup().await;
}
