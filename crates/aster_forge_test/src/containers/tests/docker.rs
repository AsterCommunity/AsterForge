//! Container lifecycle against a real Docker daemon. Every test uses a suite name unique to this
//! process and removes its containers and state directory on exit, including on failure.

use crate::containers::{
    CHECKOUT_LABEL, DEDICATED_KIND, FINGERPRINT_LABEL, KIND_LABEL, LABEL_SCHEMA, OWNER_NONCE_LABEL,
    OWNER_PID_LABEL, OwnerIdentity, SCHEMA_LABEL, SERVICE_LABEL, SHARED_KIND, SUITE_LABEL, docker,
    list, port_label, reclaim_orphaned_dedicated, reclaim_stale_shared, run_detached, status_code,
    try_remove,
};
use crate::containers::{create, reserve_loopback_port, unique_suffix};
use crate::redis::{AuthenticatedRedisTestContainer, RedisTestContainer, redis_spec};
use crate::suite::TestContainerSuite;
use bollard::Docker;
use bollard::models::{ContainerCreateBody, HostConfig, PortBinding};
use std::collections::HashMap;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const CHILD_ROLE: &str = "ASTER_FORGE_TEST_CHILD_ROLE";
const CHILD_SUITE: &str = "ASTER_FORGE_TEST_CHILD_SUITE";
const CHILD_TEST: &str = "containers::tests::docker::child_entry";

/// A uniquely named suite whose containers and state directory are removed on drop.
struct ScratchSuite(TestContainerSuite);

impl ScratchSuite {
    fn new(scope: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        Self(TestContainerSuite::new(&format!(
            "forge-ctr-{scope}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        )))
    }

    async fn slot(&self) -> Vec<String> {
        list(
            &docker(),
            &[
                (SUITE_LABEL, self.0.name()),
                (CHECKOUT_LABEL, self.0.instance()),
                (SERVICE_LABEL, "redis"),
                (KIND_LABEL, SHARED_KIND),
            ],
        )
        .await
        .into_iter()
        .filter_map(|container| container.id)
        .collect()
    }

    /// Labels that `ensure_shared` gives this suite's Redis container, declaring `host_port`.
    fn redis_labels(&self, host_port: u16) -> HashMap<String, String> {
        HashMap::from([
            (SCHEMA_LABEL.to_owned(), LABEL_SCHEMA.to_owned()),
            (SUITE_LABEL.to_owned(), self.0.name().to_owned()),
            (CHECKOUT_LABEL.to_owned(), self.0.instance().to_owned()),
            (SERVICE_LABEL.to_owned(), "redis".to_owned()),
            (KIND_LABEL.to_owned(), SHARED_KIND.to_owned()),
            (
                FINGERPRINT_LABEL.to_owned(),
                redis_spec("redis", Vec::new()).fingerprint(),
            ),
            (port_label(6379), host_port.to_string()),
        ])
    }
}

impl Drop for ScratchSuite {
    fn drop(&mut self) {
        let name = self.0.name().to_owned();
        run_detached(
            Duration::from_mins(1),
            "scratch suite cleanup",
            async move {
                crate::containers::remove_suite_containers(&name).await;
                Ok(())
            },
        );
        let _ = std::fs::remove_dir_all(self.0.state_dir());
    }
}

/// Removes one container by id on drop, for containers no label-based cleanup can find.
struct RemoveOnDrop(String);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let id = self.0.clone();
        run_detached(
            Duration::from_mins(1),
            "test container cleanup",
            async move { try_remove(&docker(), &id, true).await.map(drop) },
        );
    }
}

/// Container fabricated with arbitrary labels to simulate a broken or foreign container.
struct Forged {
    labels: HashMap<String, String>,
    cmd: Vec<String>,
    publish: Option<(u16, u16)>,
    start: bool,
}

impl Forged {
    fn new(labels: HashMap<String, String>) -> Self {
        Self {
            labels,
            cmd: vec!["sleep".to_owned(), "600".to_owned()],
            publish: None,
            start: false,
        }
    }

    async fn create(self, docker: &Docker) -> String {
        let port_bindings = self.publish.map(|(container, host)| {
            HashMap::from([(
                format!("{container}/tcp"),
                Some(vec![PortBinding {
                    host_ip: Some("127.0.0.1".to_owned()),
                    host_port: Some(host.to_string()),
                }]),
            )])
        });
        let body = ContainerCreateBody {
            image: Some("redis:7-alpine".to_owned()),
            cmd: Some(self.cmd),
            exposed_ports: self
                .publish
                .map(|(container, _)| vec![format!("{container}/tcp")]),
            labels: Some(self.labels),
            host_config: Some(HostConfig {
                port_bindings,
                ..HostConfig::default()
            }),
            ..ContainerCreateBody::default()
        };
        let name = format!("aster-test-forged-{}", unique_suffix());
        // Shares the production create path, which pulls a missing image.
        let id = create(docker, &redis_spec("redis", Vec::new()), &name, body)
            .await
            .expect("forged container should be created");
        if self.start {
            docker
                .start_container(&id, None)
                .await
                .expect("forged container should start");
        }
        id
    }
}

async fn exists(docker: &Docker, id: &str) -> bool {
    match docker.inspect_container(id, None).await {
        Ok(_) => true,
        Err(error) if status_code(&error) == Some(404) => false,
        Err(error) => panic!("failed to inspect container {id}: {error}"),
    }
}

fn free_port() -> u16 {
    reserve_loopback_port()
}

async fn assert_replaced(suite: &ScratchSuite, broken: &str) {
    let docker = docker();
    let redis = RedisTestContainer::start(&suite.0).await;
    assert_ne!(
        redis.container.id, broken,
        "a broken container must not be reused"
    );
    assert!(
        !exists(&docker, broken).await,
        "the broken container must be removed"
    );
    assert_eq!(suite.slot().await, vec![redis.container.id.clone()]);
    assert!(crate::redis::answers_ping(redis.url().to_owned()).await);
}

#[tokio::test]
async fn healthy_shared_container_is_reused() {
    let suite = ScratchSuite::new("reuse");
    let first = RedisTestContainer::start(&suite.0).await;
    let second = RedisTestContainer::start(&suite.0).await;

    assert_eq!(first.container.id, second.container.id);
    assert_eq!(first.url(), second.url());
    assert_eq!(suite.slot().await, vec![first.container.id.clone()]);
}

#[tokio::test]
async fn stopped_shared_container_is_recreated() {
    let suite = ScratchSuite::new("stopped");
    let stopped = RedisTestContainer::start(&suite.0).await;
    stopped.stop().await;

    assert_replaced(&suite, &stopped.container.id).await;
}

#[tokio::test]
async fn removed_shared_container_is_recreated() {
    let suite = ScratchSuite::new("removed");
    let removed = RedisTestContainer::start(&suite.0).await;
    try_remove(&docker(), &removed.container.id, true)
        .await
        .expect("container should be removed");

    let redis = RedisTestContainer::start(&suite.0).await;
    assert_ne!(redis.container.id, removed.container.id);
    assert_eq!(suite.slot().await, vec![redis.container.id.clone()]);
}

#[tokio::test]
async fn wrong_configuration_labels_are_recreated() {
    for (label, value) in [(FINGERPRINT_LABEL, "outdated"), (SCHEMA_LABEL, "0")] {
        let suite = ScratchSuite::new("config");
        let port = free_port();
        let mut labels = suite.redis_labels(port);
        labels.insert(label.to_owned(), value.to_owned());
        let forged = Forged {
            cmd: vec!["redis-server".to_owned()],
            publish: Some((6379, port)),
            start: true,
            ..Forged::new(labels)
        }
        .create(&docker())
        .await;

        assert_replaced(&suite, &forged).await;
    }
}

#[tokio::test]
async fn wrong_or_lost_published_port_is_recreated() {
    let published = free_port();
    // Derived from the published port, so the declared port can never equal it.
    let declared = published.checked_add(1).unwrap_or(published - 1);
    for publish in [Some((6379, published)), None] {
        let suite = ScratchSuite::new("port");
        let forged = Forged {
            cmd: vec!["redis-server".to_owned()],
            publish,
            start: true,
            // The label declares a port that Docker does not publish.
            ..Forged::new(suite.redis_labels(declared))
        }
        .create(&docker())
        .await;

        assert_replaced(&suite, &forged).await;
    }
}

#[tokio::test]
async fn unresponsive_service_is_recreated() {
    let suite = ScratchSuite::new("unresponsive");
    let port = free_port();
    // Labels and published port are all correct, but nothing answers PING behind the port.
    let forged = Forged {
        publish: Some((6379, port)),
        start: true,
        ..Forged::new(suite.redis_labels(port))
    }
    .create(&docker())
    .await;

    assert_replaced(&suite, &forged).await;
}

/// This test binary re-run as a child process in one role. Its output goes to files, so nothing
/// is buffered in memory and failures report bounded tails. Dropping it kills and reaps the child,
/// so a failing parent never leaves one running.
struct TestChild {
    child: std::process::Child,
    output: crate::temp::TestTempDir,
}

impl TestChild {
    fn spawn(role: &str, suite: &TestContainerSuite) -> Self {
        let output = crate::temp::TestTempDir::new("container-child");
        let file = |name: &str| std::fs::File::create(output.join(name)).expect("child log file");
        let child = Command::new(std::env::current_exe().expect("test binary path"))
            .args([CHILD_TEST, "--exact", "--ignored", "--nocapture"])
            .env(CHILD_ROLE, role)
            .env(CHILD_SUITE, suite.name())
            .stdout(file("stdout"))
            .stderr(file("stderr"))
            .spawn()
            .expect("child test process should spawn");
        Self { child, output }
    }

    fn reported(&self) -> Option<String> {
        std::fs::read_to_string(self.output.join("stdout"))
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix("CONTAINER=").map(str::to_owned))
    }

    /// Waits until the child reports its container, failing with log tails if it exits first.
    fn wait_for_report(&mut self) -> String {
        let deadline = std::time::Instant::now() + Duration::from_mins(3);
        loop {
            if let Some(id) = self.reported() {
                return id;
            }
            let exited = self.child.try_wait().expect("child status").is_some();
            assert!(
                !exited && std::time::Instant::now() < deadline,
                "child did not report its container\n{}",
                self.tails()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Waits for a successful exit and returns the reported container.
    fn finish(mut self) -> String {
        let status = self.child.wait().expect("child should exit");
        match self.reported() {
            Some(id) if status.success() => id,
            _ => panic!("child failed ({status})\n{}", self.tails()),
        }
    }

    fn tails(&self) -> String {
        let tail = |name: &str| {
            let bytes = std::fs::read(self.output.join(name)).unwrap_or_default();
            String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(2048)..]).into_owned()
        };
        format!(
            "stdout tail:\n{}\nstderr tail:\n{}",
            tail("stdout"),
            tail("stderr")
        )
    }
}

impl Drop for TestChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
#[ignore = "entry point for the cross-process container tests; does nothing on its own"]
async fn child_entry() {
    use std::io::Write;
    let (Ok(role), Ok(suite)) = (std::env::var(CHILD_ROLE), std::env::var(CHILD_SUITE)) else {
        return;
    };
    let suite = TestContainerSuite::new(&suite);
    if role == "ensure-shared" {
        let redis = RedisTestContainer::start(&suite).await;
        println!("CONTAINER={}", redis.container.id);
    } else {
        // Hold the dedicated container until the parent kills this process.
        let redis = AuthenticatedRedisTestContainer::start("child-secret").await;
        println!("CONTAINER={}", redis.container.id());
        std::io::stdout().flush().expect("stdout should flush");
        tokio::time::sleep(Duration::from_mins(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_processes_end_with_exactly_one_container() {
    let suite = ScratchSuite::new("concurrent");
    let children = (0..4)
        .map(|_| TestChild::spawn("ensure-shared", &suite.0))
        .collect::<Vec<_>>();
    let ids = tokio::task::spawn_blocking(move || {
        children
            .into_iter()
            .map(TestChild::finish)
            .collect::<Vec<_>>()
    })
    .await
    .expect("children should be collected");

    assert!(ids.iter().all(|id| *id == ids[0]), "children saw {ids:?}");
    assert_eq!(suite.slot().await, vec![ids[0].clone()]);
}

#[tokio::test]
async fn dedicated_container_is_removed_on_drop_in_a_current_thread_runtime() {
    let redis = AuthenticatedRedisTestContainer::start("drop-secret").await;
    let id = redis.container.id().to_owned();
    drop(redis);

    assert!(!exists(&docker(), &id).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dedicated_container_is_removed_on_drop_in_a_multi_thread_runtime() {
    let redis = AuthenticatedRedisTestContainer::start("drop-secret").await;
    let id = redis.container.id().to_owned();
    drop(redis);

    assert!(!exists(&docker(), &id).await);
}

#[tokio::test]
async fn dedicated_container_is_removed_by_explicit_cleanup() {
    let redis = AuthenticatedRedisTestContainer::start("cleanup-secret").await;
    let id = redis.container.id().to_owned();
    let labels = docker()
        .inspect_container(&id, None)
        .await
        .expect("dedicated container should exist")
        .config
        .and_then(|config| config.labels)
        .unwrap_or_default();
    assert_eq!(
        labels.get(KIND_LABEL).map(String::as_str),
        Some(DEDICATED_KIND)
    );
    assert_eq!(
        labels.get(OWNER_PID_LABEL),
        Some(&std::process::id().to_string())
    );
    assert_eq!(
        labels.get(OWNER_NONCE_LABEL),
        Some(&OwnerIdentity::current().nonce)
    );

    redis.cleanup().await;
    assert!(!exists(&docker(), &id).await);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn reaper_removes_dedicated_container_of_a_killed_owner() {
    let suite = ScratchSuite::new("owner");
    let (id, mut owner) = tokio::task::spawn_blocking({
        let suite = suite.0.clone();
        move || {
            let mut owner = TestChild::spawn("own-dedicated", &suite);
            (owner.wait_for_report(), owner)
        }
    })
    .await
    .expect("owner should report its container");
    let _container = RemoveOnDrop(id.clone());
    let docker = docker();

    reclaim_orphaned_dedicated(&docker).await;
    assert!(
        exists(&docker, &id).await,
        "a live owner's container is kept"
    );

    owner.child.kill().expect("owner should be killed");
    owner.child.wait().expect("owner should be reaped");
    reclaim_orphaned_dedicated(&docker).await;
    assert!(
        !exists(&docker, &id).await,
        "a killed owner's container is reclaimed"
    );
}

#[tokio::test]
async fn unlabelled_and_foreign_containers_are_never_touched() {
    let suite = ScratchSuite::new("unlabelled");
    let other = ScratchSuite::new("unlabelled-other");
    let docker = docker();
    let unlabelled = Forged::new(HashMap::new()).create(&docker).await;
    let _unlabelled = RemoveOnDrop(unlabelled.clone());
    let foreign = Forged::new(other.redis_labels(free_port()))
        .create(&docker)
        .await;

    let _redis = RedisTestContainer::start(&suite.0).await;
    reclaim_stale_shared(&docker, suite.0.name(), "redis", "current", Duration::ZERO).await;
    reclaim_orphaned_dedicated(&docker).await;
    assert_eq!(suite.0.remove_containers().await, 1);

    assert!(exists(&docker, &unlabelled).await);
    assert!(exists(&docker, &foreign).await);
}

#[tokio::test]
async fn stale_stopped_containers_past_the_ttl_are_reclaimed_and_current_ones_kept() {
    let suite = ScratchSuite::new("stale");
    let docker = docker();
    let in_other_checkout = |fingerprint: &str| {
        let mut labels = suite.redis_labels(free_port());
        labels.insert(CHECKOUT_LABEL.to_owned(), "other-checkout".to_owned());
        labels.insert(FINGERPRINT_LABEL.to_owned(), fingerprint.to_owned());
        labels
    };
    let current = redis_spec("redis", Vec::new()).fingerprint();
    let stale = Forged::new(in_other_checkout("outdated"))
        .create(&docker)
        .await;
    let kept = Forged::new(in_other_checkout(&current))
        .create(&docker)
        .await;
    let running_stale = Forged {
        start: true,
        ..Forged::new(in_other_checkout("outdated"))
    }
    .create(&docker)
    .await;
    let mut old_schema_labels = in_other_checkout(&current);
    old_schema_labels.insert(SCHEMA_LABEL.to_owned(), "0".to_owned());
    old_schema_labels.insert(SERVICE_LABEL.to_owned(), "postgres".to_owned());
    let old_schema = Forged::new(old_schema_labels).create(&docker).await;

    let reclaim = |ttl| reclaim_stale_shared(&docker, suite.0.name(), "redis", &current, ttl);
    assert_eq!(
        reclaim(Duration::from_hours(1)).await,
        0,
        "younger than the TTL"
    );
    assert!(exists(&docker, &stale).await);

    assert_eq!(reclaim(Duration::ZERO).await, 2);
    assert!(!exists(&docker, &stale).await);
    assert!(!exists(&docker, &old_schema).await);
    assert!(exists(&docker, &kept).await, "current fingerprint is kept");
    assert!(
        exists(&docker, &running_stale).await,
        "a running container may be in use"
    );
}

#[tokio::test]
async fn shared_redis_restarts_on_the_same_port_after_stop() {
    let suite = ScratchSuite::new("restart");
    let redis = RedisTestContainer::start(&suite.0).await;
    redis.stop().await;
    assert!(!crate::redis::answers_ping(redis.url().to_owned()).await);

    redis.restart().await;
    assert!(crate::redis::answers_ping(redis.url().to_owned()).await);
}
