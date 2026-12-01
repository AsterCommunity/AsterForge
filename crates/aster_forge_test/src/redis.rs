//! Shared reusable Redis container for integration tests.
//!
//! The container is shared by suite name and reused across runs, so data persists between test
//! processes. Tests should use unique key prefixes or clean up after themselves.

use crate::containers::{ContainerSpec, DedicatedContainer, Endpoint, SharedContainer};
use crate::suite::TestContainerSuite;
use crate::wait::wait_until;
use aster_forge_utils::url::url_with_credentials;
use std::time::Duration;

const REDIS_PORT: u16 = 6379;

/// Handle to the suite's shared Redis container.
pub struct RedisTestContainer {
    url: String,
    pub(crate) container: SharedContainer,
}

/// Isolated Redis container configured with a caller-provided raw password.
///
/// Unlike [`RedisTestContainer`], this fixture is not shared or reused because authentication is
/// process-wide Redis state. The exposed base URL never contains the password. The container
/// belongs to the current process: [`Self::cleanup`] removes it, dropping the handle removes it
/// best-effort, and a later test process reclaims it if this one is killed.
pub struct AuthenticatedRedisTestContainer {
    base_url: String,
    pub(crate) container: DedicatedContainer,
}

pub(crate) fn redis_spec(service: &'static str, cmd: Vec<String>) -> ContainerSpec {
    ContainerSpec {
        service,
        image: "redis",
        tag: "7-alpine",
        env: Vec::new(),
        cmd,
        ports: &[REDIS_PORT],
        shm_size: None,
    }
}

fn endpoint_url(endpoint: &Endpoint) -> String {
    format!("redis://127.0.0.1:{}/0", endpoint.host_port(REDIS_PORT))
}

pub(crate) async fn answers_ping(url: String) -> bool {
    let Ok(client) = redis::Client::open(url) else {
        return false;
    };
    let Ok(mut connection) = client.get_multiplexed_async_connection().await else {
        return false;
    };
    redis::cmd("PING")
        .query_async::<String>(&mut connection)
        .await
        .is_ok_and(|response| response == "PONG")
}

impl AuthenticatedRedisTestContainer {
    /// Starts an isolated Redis server that requires `password`.
    ///
    /// # Panics
    ///
    /// Panics when the container cannot be created, the credential URL is invalid, or Redis does
    /// not become ready before the timeout.
    pub async fn start(password: &str) -> Self {
        let spec = redis_spec(
            "redis-authenticated",
            vec![
                "redis-server".to_owned(),
                "--requirepass".to_owned(),
                password.to_owned(),
            ],
        );
        let password = password.to_owned();
        let container = DedicatedContainer::start(&spec, |endpoint| {
            let credential_url = url_with_credentials(
                &endpoint_url(&endpoint),
                None,
                Some(&password),
                "authenticated Redis test container base URL",
            )
            .expect("authenticated Redis test URL should accept credentials");
            answers_ping(credential_url.to_string())
        })
        .await;

        Self {
            base_url: endpoint_url(&container.endpoint),
            container,
        }
    }

    /// Returns the Redis base URL without userinfo.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Removes the container and waits for Docker to confirm it.
    ///
    /// # Panics
    ///
    /// Panics when Docker fails to remove the container.
    pub async fn cleanup(self) {
        self.container.cleanup().await;
    }
}

impl RedisTestContainer {
    /// Ensures one healthy shared Redis container exists and returns a handle to it.
    ///
    /// A reused container must be running, carry the current configuration labels, publish its
    /// declared host port and answer `PING`; otherwise it is removed and recreated.
    ///
    /// # Panics
    ///
    /// Panics when Docker fails or a freshly created container does not answer `PING`.
    pub async fn start(suite: &TestContainerSuite) -> Self {
        let container =
            crate::containers::ensure_shared(suite, &redis_spec("redis", Vec::new()), |endpoint| {
                answers_ping(endpoint_url(&endpoint))
            })
            .await;
        Self {
            url: endpoint_url(&container.endpoint),
            container,
        }
    }

    /// Returns the Redis URL, for example `redis://127.0.0.1:6379/0`.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Stops Redis immediately to simulate a broker outage.
    ///
    /// Another process that ensures this suite's Redis while it is stopped replaces it, so outage
    /// tests should use a suite of their own.
    ///
    /// # Panics
    ///
    /// Panics when the container runtime fails to stop Redis.
    pub async fn stop(&self) {
        let options = bollard::query_parameters::StopContainerOptions {
            t: Some(0),
            ..Default::default()
        };
        crate::containers::docker()
            .stop_container(&self.container.id, Some(options))
            .await
            .expect("failed to stop Redis test container");
    }

    /// Restarts a previously stopped Redis container on the same host port.
    ///
    /// # Panics
    ///
    /// Panics when restart fails or Redis does not answer `PING` before the timeout.
    pub async fn restart(&self) {
        crate::containers::docker()
            .start_container(&self.container.id, None)
            .await
            .expect("failed to restart Redis test container");
        let ready = wait_until(Duration::from_secs(90), Duration::from_millis(250), || {
            answers_ping(self.url.clone())
        })
        .await;
        assert!(ready, "restarted Redis test container did not answer PING");
    }
}
