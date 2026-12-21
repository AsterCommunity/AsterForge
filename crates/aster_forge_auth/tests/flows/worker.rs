//! The worker and the request path (`SQLite`): refusals, drain, dedupe, a full queue, malformed
//! input, and a request path that never touches a store.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]

use std::time::{Duration, Instant};

use aster_forge_logging::test_support::CapturedLogs;

use super::*;

/// A running worker and the signal that ends it.
pub(super) struct Running {
    pub(super) stop: oneshot::Sender<()>,
    pub(super) task: JoinHandle<()>,
}

pub(super) fn start(worker: DeferredMailWorker<Hooks>) -> Running {
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(worker.run(async move {
        let _ = stopped.await;
    }));
    Running { stop, task }
}

impl Running {
    /// Shuts the worker down and waits until it delivered every waiting request.
    pub(super) async fn drain(self) {
        let _ = self.stop.send(());
        self.task.await.expect("the worker ends");
    }
}

/// Runs `requests` (flow, identifier) through a fresh worker and waits until it delivered them.
pub(super) async fn deliver(world: &World, requests: &[(MailFlow, &str)]) {
    let (flows, worker) = world.flows();
    let running = start(worker);
    for (flow, identifier) in requests {
        let queued = match flow {
            MailFlow::PasswordReset => {
                flows.request_password_reset(identifier, &REQUEST, "request")
            }
            MailFlow::Activation => flows.request_activation(identifier, &REQUEST, "request"),
            MailFlow::AddressTaken => panic!("a notice is queued by a registration"),
            MailFlow::EmailChange => panic!("an email change is asked for in a session"),
        };
        queued.expect("queued");
    }
    running.drain().await;
}

async fn sqlite_world() -> (aster_forge_test::database::TestDatabase, World) {
    let (database, db) = Backend::Sqlite.open().await;
    (database, world(db).await)
}

/// Waits until the hooks locked `count` profiles: a delivery in flight reached the gate. On
/// `SQLite` the second delivery in flight waits for the writer lock at `BEGIN IMMEDIATE` instead,
/// so both of the worker's slots are busy once the first is at the gate.
pub(super) async fn profile_locks_reach(hooks: &Hooks, count: u32) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while hooks.0.profile_locks.load(Ordering::SeqCst) < count {
        assert!(Instant::now() < deadline, "deliveries did not start");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Before the worker runs, after it ends, and once its future is dropped unpolled, every request
/// is refused alike; while it runs, accepted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_worker_refuses_until_it_runs_and_after_it_ends() {
    let (database, world) = sqlite_world().await;
    let (flows, worker) = world.flows();
    assert_eq!(
        flows.request_password_reset("a@example.com", &REQUEST, "request"),
        Err(RequestRefused::WorkerStopped),
        "not started"
    );
    let running = start(worker);
    assert_eq!(
        flows.request_password_reset("a@example.com", &REQUEST, "request"),
        Ok(())
    );
    running.drain().await;
    assert_eq!(
        flows.request_password_reset("a@example.com", &REQUEST, "request"),
        Err(RequestRefused::WorkerStopped),
        "ended"
    );
    let (flows, worker) = world.flows();
    drop(worker.run(async {}));
    assert_eq!(
        flows.request_password_reset("a@example.com", &REQUEST, "request"),
        Err(RequestRefused::WorkerStopped),
        "its future dropped"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Requests waiting when the shutdown comes are delivered before the worker ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_worker_drains_on_shutdown() {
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
            .request_password_reset(&format!("user{id}@example.com"), &REQUEST, "request")
            .expect("queued");
    }
    profile_locks_reach(&world.hooks, 1).await;
    let _ = running.stop.send(());
    gate.add_permits(10);
    running.task.await.expect("the worker ends");
    assert_eq!(
        world.mails().await.len(),
        5,
        "every waiting request was delivered"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A request for an address that already waits is not queued again: one delivery for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_entry_per_waiting_address() {
    let (database, world) = sqlite_world().await;
    for id in 1..=3 {
        seed(&world.db, id, "assumed", "active").await;
    }
    let gate = Arc::new(Semaphore::new(0));
    *world.hooks.0.gate.lock().expect("gate") = Some(gate.clone());
    let (flows, worker) = world.flows();
    let running = start(worker);
    flows
        .request_password_reset("user1@example.com", &REQUEST, "request")
        .expect("queued");
    flows
        .request_password_reset("user2@example.com", &REQUEST, "request")
        .expect("queued");
    profile_locks_reach(&world.hooks, 1).await;
    for _ in 0..3 {
        flows
            .request_password_reset("User3@Example.COM", &REQUEST, "request")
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

/// With the worker busy and the queue full, a request is refused as `Full`, and the first such
/// answer of the episode logs one WARN. One thread, so the worker's first poll takes both
/// requests into its two slots before either delivery runs (and before the exact capacity is
/// counted), whatever the scheduler would do with more threads.
#[tokio::test]
async fn a_full_queue_refuses_and_warns_once() {
    let (database, world) = sqlite_world().await;
    seed(&world.db, 1, "assumed", "active").await;
    seed(&world.db, 2, "assumed", "active").await;
    let gate = Arc::new(Semaphore::new(0));
    *world.hooks.0.gate.lock().expect("gate") = Some(gate.clone());
    let (flows, worker) = world.flows();
    let running = start(worker);
    flows
        .request_password_reset("user1@example.com", &REQUEST, "request")
        .expect("queued");
    flows
        .request_password_reset("user2@example.com", &REQUEST, "request")
        .expect("queued");
    profile_locks_reach(&world.hooks, 1).await;
    let logs = CapturedLogs::new();
    logs.capture(|| {
        for index in 0..aster_forge_auth::flows::DEFERRED_QUEUE_CAPACITY {
            assert_eq!(
                flows.request_password_reset(
                    &format!("nobody{index}@example.com"),
                    &REQUEST,
                    "request"
                ),
                Ok(()),
                "a request with room is queued"
            );
        }
        for index in 0..3 {
            assert_eq!(
                flows.request_password_reset(
                    &format!("overflow{index}@example.com"),
                    &REQUEST,
                    "request"
                ),
                Err(RequestRefused::Full),
                "a full queue refuses"
            );
        }
        assert_eq!(
            flows.request_activation("overflow@example.com", &REQUEST, "request"),
            Err(RequestRefused::Full),
            "a full queue refuses the activation mail too"
        );
    });
    let warnings = logs
        .events()
        .iter()
        .filter(|event| event.message == "account flow queue full: requests are refused")
        .count();
    assert_eq!(warnings, 1, "one WARN per episode");
    gate.add_permits(10);
    running.drain().await;
    assert_eq!(world.mails().await.len(), 2);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// An address or identifier that does not parse is refused at once, worker or not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn malformed_input_is_refused() {
    let (database, world) = sqlite_world().await;
    let (flows, worker) = world.flows();
    assert_eq!(
        flows.request_password_reset("not an address", &REQUEST, "request"),
        Err(RequestRefused::Malformed)
    );
    let running = start(worker);
    assert_eq!(
        flows.request_password_reset("not an address", &REQUEST, "request"),
        Err(RequestRefused::Malformed)
    );
    assert_eq!(
        flows.request_activation("x", &REQUEST, "request"),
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
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_request_path_does_no_store_work() {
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
                flows.request_password_reset(&address, &REQUEST, "request"),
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

/// With password sign-in off, a reset request is refused at once for every input, an address
/// or not, worker or not; so are the activation mail and the taken-address notice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn password_sign_in_off_refuses_resets_at_once() {
    let (database, world) = sqlite_world().await;
    let (flows, worker) = world.flows_with(policy(PasswordSignIn::Disabled));
    for input in ["user1@example.com", "nobody@example.com", "not an address"] {
        assert_eq!(
            flows.request_password_reset(input, &REQUEST, "request"),
            Err(RequestRefused::Disabled),
            "{input}, no worker"
        );
    }
    let running = start(worker);
    for input in ["user1@example.com", "nobody@example.com", "not an address"] {
        assert_eq!(
            flows.request_password_reset(input, &REQUEST, "request"),
            Err(RequestRefused::Disabled),
            "{input}"
        );
    }
    assert_eq!(
        flows.request_activation("user1", &REQUEST, "request"),
        Err(RequestRefused::Disabled),
        "no activation either: it takes the password"
    );
    running.drain().await;
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A reset queued before password sign-in is switched off is dropped by the worker; one already
/// being delivered goes on. New requests are refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_reset_is_dropped_once_password_sign_in_is_off() {
    let (database, world) = sqlite_world().await;
    for id in 1..=3 {
        seed(&world.db, id, "assumed", "active").await;
    }
    let gate = Arc::new(Semaphore::new(0));
    *world.hooks.0.gate.lock().expect("gate") = Some(gate.clone());
    let (flows, worker) = world.flows();
    let running = start(worker);
    for id in 1..=3 {
        flows
            .request_password_reset(&format!("user{id}@example.com"), &REQUEST, "request")
            .expect("queued");
    }
    profile_locks_reach(&world.hooks, 1).await;
    flows.set_policy(policy(PasswordSignIn::Disabled));
    assert_eq!(
        flows.request_password_reset("user1@example.com", &REQUEST, "request"),
        Err(RequestRefused::Disabled)
    );
    gate.add_permits(10);
    running.drain().await;
    let mailed: Vec<String> = world
        .mails()
        .await
        .into_iter()
        .map(|sent| sent.to)
        .collect();
    assert!(
        !mailed.contains(&"user3@example.com".to_owned()),
        "the queued reset was dropped: {mailed:?}"
    );
    assert!(
        mailed.contains(&"user1@example.com".to_owned()),
        "the one in delivery went on"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Requests refused for want of a worker log one ERROR when the refusals begin, not one each;
/// the worker's start logs an INFO with how many were refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refusals_log_once_per_episode() {
    let (database, world) = sqlite_world().await;
    let (flows, worker) = world.flows();
    let logs = CapturedLogs::new();
    let running = logs.capture(|| {
        for _ in 0..3 {
            assert_eq!(
                flows.request_password_reset("a@example.com", &REQUEST, "request"),
                Err(RequestRefused::WorkerStopped)
            );
        }
        start(worker)
    });
    let events = logs.events();
    let errors = events
        .iter()
        .filter(|event| {
            event.message
                == "account flow requests refused: the deferred mail worker is not running"
        })
        .count();
    assert_eq!(errors, 1, "one ERROR for the episode");
    let started = events
        .iter()
        .find(|event| event.message == "the deferred mail worker runs")
        .expect("the start is logged");
    assert_eq!(started.field("refused_before"), Some("3"));
    running.drain().await;
    world.db.close().await.expect("close");
    database.cleanup().await;
}
