//! Redis containers for integration tests.
//!
//! [`RedisTestContainer`] is the checkout's shared, reusable Redis: data persists between test
//! processes, so tests must use unique key prefixes or clean up after themselves, and they must
//! never stop it. Outage tests use [`DedicatedRedisTestContainer`], which belongs to one handle.

use crate::lifecycle::DedicatedContainer;
use crate::lifecycle::{ContainerSpec, PublishedPorts, ensure_shared, start_dedicated};
use crate::state::{ContainerLease, ContainerStateLock};
use crate::suite::{CheckoutIdentity, TestContainerSuite};
use crate::wait::wait_until;
use aster_forge_utils::url::url_with_credentials;
use std::time::Duration;

const REDIS_PORT: u16 = 6379;

/// Handle to the checkout's shared Redis container.
pub struct RedisTestContainer {
    url: String,
    _lease: ContainerLease,
}

/// Redis container owned by one handle and removed when it drops.
///
/// Use it for tests that stop and restart Redis to simulate an outage; stopping the shared
/// [`RedisTestContainer`] would break every concurrent test process of the checkout. Its host
/// port is fixed when it starts, so the URL survives [`Self::stop`] and [`Self::restart`].
pub struct DedicatedRedisTestContainer {
    url: String,
    container: DedicatedContainer,
}

/// Isolated Redis container configured with a caller-provided raw password.
///
/// Unlike [`RedisTestContainer`], this fixture is not shared or reused because authentication is
/// process-wide Redis state. The exposed base URL never contains the password.
pub struct AuthenticatedRedisTestContainer {
    base_url: String,
    _container: DedicatedContainer,
}

impl AuthenticatedRedisTestContainer {
    /// Starts an isolated Redis server that requires `password`.
    ///
    /// # Panics
    ///
    /// Panics when the container or port cannot be created, the credential URL is invalid, or
    /// Redis does not become ready before the timeout.
    pub async fn start(password: &str) -> Self {
        let spec = ContainerSpec {
            cmd: vec![
                "redis-server".to_owned(),
                "--requirepass".to_owned(),
                password.to_owned(),
            ],
            ..shared_redis_spec()
        };
        let (container, ports, _name) = start_dedicated(
            &CheckoutIdentity::current(),
            &spec,
            |ports: PublishedPorts| {
                let url = authenticated_url(&base_url(&ports), password);
                async move { ping(&url).await }
            },
        )
        .await;
        Self {
            base_url: base_url(&ports),
            _container: container,
        }
    }

    /// Returns the Redis base URL without userinfo.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }
}

impl RedisTestContainer {
    /// Starts (or reuses) the checkout's shared Redis container once it answers `PING`.
    ///
    /// A reused container that is stopped or lost its port mapping is restarted in place
    /// (keeping its data) while test processes are registered on it, and recreated when none
    /// are. A running container that does not answer is recreated only without registered
    /// processes; otherwise startup panics and names them. See the crate documentation for
    /// the lifecycle contract.
    ///
    /// # Panics
    ///
    /// Panics when shared state, Docker, container startup, or Redis readiness fails.
    pub async fn start(suite: &TestContainerSuite) -> Self {
        let lock = ContainerStateLock::acquire(suite, "redis");
        let mut state = lock.load();
        let _ = state.prune_stale_before_current_execution();
        state.register_current_process();
        lock.save(&state);
        drop(lock);

        let ports = ensure_shared(suite.checkout(), &shared_redis_spec(), probe_redis_ports)
            .await
            .ports;
        Self {
            url: base_url(&ports),
            _lease: ContainerLease::new(suite.clone(), "redis"),
        }
    }

    /// Returns the Redis URL, for example `redis://127.0.0.1:6379/0`.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }
}

impl DedicatedRedisTestContainer {
    /// Starts a Redis container owned by this handle and waits for `PING`.
    ///
    /// # Panics
    ///
    /// Panics when a host port cannot be reserved, the container cannot start, or Redis does
    /// not become ready.
    pub async fn start() -> Self {
        let (container, ports, _name) = start_dedicated(
            &CheckoutIdentity::current(),
            &shared_redis_spec(),
            probe_redis_ports,
        )
        .await;
        Self {
            url: base_url(&ports),
            container,
        }
    }

    /// Returns the Redis URL, which stays stable across [`Self::stop`] and [`Self::restart`].
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Stops Redis immediately to simulate a broker outage.
    ///
    /// # Panics
    ///
    /// Panics when the container runtime fails to stop Redis.
    pub async fn stop(&self) {
        self.container
            .stop()
            .await
            .expect("failed to stop dedicated Redis test container");
    }

    /// Restarts a previously stopped Redis container on the same host port.
    ///
    /// # Panics
    ///
    /// Panics when restart or the Redis readiness check fails.
    pub async fn restart(&self) {
        self.container
            .start()
            .await
            .expect("failed to restart dedicated Redis test container");
        wait_for_redis(&self.url, "restarted dedicated Redis test container").await;
    }
}

pub(crate) fn shared_redis_spec() -> ContainerSpec {
    ContainerSpec {
        backend: "redis",
        image: "redis",
        tag: "7-alpine",
        ports: vec![REDIS_PORT],
        env: Vec::new(),
        cmd: Vec::new(),
        shm_size: None,
        partition: None,
    }
}

pub(crate) async fn probe_redis_ports(ports: PublishedPorts) -> bool {
    ping(&base_url(&ports)).await
}

fn base_url(ports: &PublishedPorts) -> String {
    format!("redis://127.0.0.1:{}/0", ports.host_port(REDIS_PORT))
}

fn authenticated_url(base_url: &str, password: &str) -> String {
    url_with_credentials(
        base_url,
        None,
        Some(password),
        "authenticated Redis test container base URL",
    )
    .expect("authenticated Redis test URL should accept credentials")
    .to_string()
}

/// One `PING` attempt bounded to five seconds, so a server that accepts connections but never
/// answers cannot stall a readiness wait past its deadline.
async fn ping(url: &str) -> bool {
    let Ok(client) = redis::Client::open(url) else {
        return false;
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        let Ok(mut connection) = client.get_multiplexed_async_connection().await else {
            return false;
        };
        redis::cmd("PING")
            .query_async::<String>(&mut connection)
            .await
            .is_ok_and(|response| response == "PONG")
    })
    .await
    .unwrap_or(false)
}

async fn wait_for_redis(url: &str, context: &str) {
    let ready = wait_until(Duration::from_secs(90), Duration::from_millis(250), || {
        ping(url)
    })
    .await;
    assert!(ready, "{context} did not answer PING before timeout");
}
