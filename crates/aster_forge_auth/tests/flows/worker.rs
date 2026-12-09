//! The worker and the request path (`SQLite`): refusals, drain, dedupe, a full queue, malformed
//! input, and a request path that never touches a store.

use std::time::{Duration, Instant};

use aster_forge_logging::test_support::CapturedLogs;

use super::*;

async fn sqlite_world() -> (aster_forge_test::database::TestDatabase, World) {
    let (database, db) = Backend::Sqlite.open().await;
    (database, world(db).await)
}

/// Waits until the hooks locked `count` profiles: a delivery in flight reached the gate. On
/// `SQLite` the second delivery in flight waits for the writer lock at `BEGIN IMMEDIATE` instead,
/// so both of the worker's slots are busy once the first is at the gate.
async fn profile_locks_reach(hooks: &Hooks, count: u32) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while hooks.0.profile_locks.load(Ordering::SeqCst) < count {
        assert!(Instant::now() < deadline, "deliveries did not start");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Before the worker runs, after it ends, and once its future is dropped unpolled, every request
/// is refused alike; while it runs, accepted.
pub(super) async fn the_worker_refuses_until_it_runs_and_after_it_ends() {
    let (database, world) = sqlite_world().await;
    let (flows, worker) = world.flows();
    assert_eq!(
        flows.request_password_reset("a@example.com", "request"),
        Err(RequestRefused::WorkerStopped),
        "not started"
    );
    let running = start(worker);
    assert_eq!(
        flows.request_password_reset("a@example.com", "request"),
        Ok(())
    );
    running.drain().await;
    assert_eq!(
        flows.request_password_reset("a@example.com", "request"),
        Err(RequestRefused::WorkerStopped),
        "ended"
    );
    let (flows, worker) = world.flows();
    drop(worker.run(async {}));
    assert_eq!(
        flows.request_password_reset("a@example.com", "request"),
        Err(RequestRefused::WorkerStopped),
        "its future dropped"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Requests waiting when the shutdown comes are delivered before the worker ends.
pub(super) async fn the_worker_drains_on_shutdown() {
    let (database, world) = sqlite_world().await;
    for id in 1..=5 {
        seed(&world.db, id, "assumed", "active").await;
    }
    let gate = Arc::new(Semaphore::new(0));
    *world.hooks.0.gate.lock().expect("gate") = Some(gate.clone());
    let (flows, worker) = world.flows();
    let running = start(worker);
    for id in 1..=5 {
        flows
            .request_password_reset(&format!("user{id}@example.com"), "request")
            .expect("queued");
    }
    profile_locks_reach(&world.hooks, 1).await;
    let _ = running.stop.send(());
    gate.add_permits(10);
    running.task.await.expect("the worker ends");
    assert_eq!(
        world.hooks.mails().len(),
        5,
        "every waiting request was delivered"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A request for an address that already waits is not queued again: one delivery for it.
pub(super) async fn one_entry_per_waiting_address() {
    let (database, world) = sqlite_world().await;
    for id in 1..=3 {
        seed(&world.db, id, "assumed", "active").await;
    }
    let gate = Arc::new(Semaphore::new(0));
    *world.hooks.0.gate.lock().expect("gate") = Some(gate.clone());
    let (flows, worker) = world.flows();
    let running = start(worker);
    flows
        .request_password_reset("user1@example.com", "request")
        .expect("queued");
    flows
        .request_password_reset("user2@example.com", "request")
        .expect("queued");
    profile_locks_reach(&world.hooks, 1).await;
    for _ in 0..3 {
        flows
            .request_password_reset("User3@Example.COM", "request")
            .expect("accepted");
    }
    gate.add_permits(10);
    running.drain().await;
    assert_eq!(
        world.hooks.0.profile_locks.load(Ordering::SeqCst),
        3,
        "user3 was delivered once"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// With the worker busy and the queue full, a request is answered as accepted and dropped, and
/// the first such answer of the episode logs one WARN.
pub(super) async fn a_full_queue_answers_alike_and_warns_once() {
    let (database, world) = sqlite_world().await;
    seed(&world.db, 1, "assumed", "active").await;
    seed(&world.db, 2, "assumed", "active").await;
    let gate = Arc::new(Semaphore::new(0));
    *world.hooks.0.gate.lock().expect("gate") = Some(gate.clone());
    let (flows, worker) = world.flows();
    let running = start(worker);
    flows
        .request_password_reset("user1@example.com", "request")
        .expect("queued");
    flows
        .request_password_reset("user2@example.com", "request")
        .expect("queued");
    profile_locks_reach(&world.hooks, 1).await;
    let logs = CapturedLogs::new();
    logs.capture(|| {
        for index in 0..aster_forge_auth::flows::DEFERRED_QUEUE_CAPACITY + 3 {
            assert_eq!(
                flows.request_password_reset(&format!("nobody{index}@example.com"), "request"),
                Ok(()),
                "a full queue answers as accepted"
            );
        }
    });
    let warnings = logs
        .events()
        .iter()
        .filter(|event| {
            event.message == "account flow queue full: requests are answered but dropped"
        })
        .count();
    assert_eq!(warnings, 1, "one WARN per episode");
    gate.add_permits(10);
    running.drain().await;
    assert_eq!(world.hooks.mails().len(), 2);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// An address or identifier that does not parse is refused at once, worker or not.
pub(super) async fn malformed_input_is_refused() {
    let (database, world) = sqlite_world().await;
    let (flows, worker) = world.flows();
    assert_eq!(
        flows.request_password_reset("not an address", "request"),
        Err(RequestRefused::Malformed)
    );
    let running = start(worker);
    assert_eq!(
        flows.request_password_reset("not an address", "request"),
        Err(RequestRefused::Malformed)
    );
    assert_eq!(
        flows.request_activation("x", "request"),
        Err(RequestRefused::Malformed),
        "too short a username"
    );
    running.drain().await;
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The request path makes no store call: with the database closed it still queues, for known and
/// unknown addresses alike, and it takes the same time for both beyond noise (the median of 200
/// each, within a millisecond).
pub(super) async fn the_request_path_does_no_store_work() {
    let (database, world) = sqlite_world().await;
    for id in 1..=200 {
        seed(&world.db, id, "assumed", "active").await;
    }
    let (flows, worker) = world.flows();
    let running = start(worker);
    world.db.clone().close().await.expect("close");
    let mut known = Vec::new();
    let mut unknown = Vec::new();
    for id in 1..=200 {
        for (address, times) in [
            (format!("user{id}@example.com"), &mut known),
            (format!("nobody{id}@example.com"), &mut unknown),
        ] {
            let started = Instant::now();
            assert_eq!(
                flows.request_password_reset(&address, "request"),
                Ok(()),
                "queued without the database"
            );
            times.push(started.elapsed());
        }
    }
    let median = |times: &mut Vec<Duration>| {
        times.sort();
        times[times.len() / 2]
    };
    let (known, unknown) = (median(&mut known), median(&mut unknown));
    assert!(
        known.abs_diff(unknown) < Duration::from_millis(1),
        "known {known:?}, unknown {unknown:?}"
    );
    running.drain().await;
    database.cleanup().await;
}
