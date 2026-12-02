//! Shared Redis service with per-test key namespaces, plus dedicated Redis containers.
//!
//! The shared server is used by every test process on the machine, so isolation comes from
//! names, not from Redis databases (pub/sub is global across database indexes): each test takes
//! a [`RedisNamespace`] and derives its cache keys, config-sync namespace and event-bus channels
//! from it. The namespace guard deletes its keys (`SCAN` + `DEL`) when dropped. The server runs
//! with `maxmemory 256mb` and `allkeys-lru`, so keys a crashed test leaves behind are evicted
//! instead of accumulating. The default user's ACL is an allowlist of the command categories Forge
//! components use (data commands, pub/sub, scripting, transactions, connection handling), minus
//! everything Redis classes as `@dangerous` or `@admin` (`FLUSHALL`, `FLUSHDB`, `KEYS`, `CONFIG`,
//! `SHUTDOWN`, `DEBUG`, `SWAPDB`, `CLIENT KILL`, `ACL`, `MONITOR`, ...) and the script and function
//! management commands, so a test that would wipe, reconfigure or block the shared server fails
//! with `NOPERM` instead.
//!
//! Tests that stop and restart Redis or need authentication use a dedicated container
//! ([`IsolatedRedisTestContainer`], [`AuthenticatedRedisTestContainer`]) instead.

use std::time::Duration;

use aster_forge_utils::url::url_with_credentials;

use crate::docker::{ProbeFuture, ServiceCache, ServiceEndpoint, ServiceSpec, start_dedicated};
use crate::resource::{Ownership, blocking_cleanup};
use crate::wait::wait_until;

const REDIS_PORT: u16 = 6379;
/// Redis image tag of every Forge test server. 7.2 or newer: the ACL names `CLIENT SETINFO`.
const REDIS_TAG: &str = "7.4-alpine";
/// Memory cap of the shared Redis server.
pub const REDIS_TEST_MAXMEMORY: &str = "256mb";
/// Eviction policy of the shared Redis server.
pub const REDIS_TEST_MAXMEMORY_POLICY: &str = "allkeys-lru";
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(15);

/// Container configuration of the shared Redis service.
#[must_use]
pub fn service_spec() -> ServiceSpec {
    ServiceSpec {
        service: "redis",
        image: "redis",
        tag: REDIS_TAG,
        cmd: [
            "redis-server",
            "--maxmemory",
            REDIS_TEST_MAXMEMORY,
            "--maxmemory-policy",
            REDIS_TEST_MAXMEMORY_POLICY,
            "--save",
            "",
            "--appendonly",
            "no",
            // Tests share this server, isolated only by key prefix: commands that wipe,
            // reconfigure or block it for everyone are refused server-side (NOPERM), whatever the
            // client code does. Rules apply in order: allow what Forge components use, then take
            // away the dangerous and administrative commands inside those categories.
            "--user",
            "default",
            "on",
            "nopass",
            "~*",
            "&*",
            "+@read",
            "+@write",
            "+@keyspace",
            "+@pubsub",
            "+@scripting",
            "+@transaction",
            "+@connection",
            "-@dangerous",
            "-@admin",
            "-script|flush",
            "-script|kill",
            "-script|debug",
            "-function",
            "+client|setinfo",
            "+client|setname",
            "+client|getname",
            "+client|id",
        ]
        .map(str::to_owned)
        .to_vec(),
        env: Vec::new(),
        ports: vec![REDIS_PORT],
        shm_size: None,
        probe,
    }
}

fn probe(endpoint: ServiceEndpoint) -> ProbeFuture {
    Box::pin(async move { ping(&redis_url(endpoint.port(REDIS_PORT))).await })
}

fn redis_url(port: u16) -> String {
    format!("redis://127.0.0.1:{port}/0")
}

async fn ping(url: &str) -> Result<(), String> {
    let client = redis::Client::open(url).map_err(|error| error.to_string())?;
    let mut connection = client
        .get_multiplexed_async_connection()
        .await
        .map_err(|error| error.to_string())?;
    let response: String = redis::cmd("PING")
        .query_async(&mut connection)
        .await
        .map_err(|error| error.to_string())?;
    if response == "PONG" {
        Ok(())
    } else {
        Err(format!("PING answered {response:?}"))
    }
}

/// Handle to the machine-wide shared Redis service.
#[derive(Clone, Debug)]
pub struct RedisService {
    url: String,
}

/// Ensures the shared Redis container and returns its handle (cached per process while the
/// container is unchanged).
///
/// # Panics
///
/// Panics when Docker or Redis is unusable.
pub async fn redis() -> RedisService {
    static SERVICE: ServiceCache<RedisService> = ServiceCache::new();
    SERVICE
        .get(&service_spec(), |endpoint| async move {
            RedisService {
                url: redis_url(endpoint.port(REDIS_PORT)),
            }
        })
        .await
}

impl RedisService {
    /// Redis URL, for example `redis://127.0.0.1:32768/0`.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// A fresh namespace for one test.
    #[must_use]
    pub fn namespace(&self) -> RedisNamespace {
        let random = uuid::Uuid::new_v4().simple().to_string();
        RedisNamespace {
            url: self.url.clone(),
            prefix: format!("t_{}:", &random[..16]),
            ownership: Ownership::Owned,
        }
    }
}

/// A per-test key and channel namespace on the shared Redis server.
///
/// Every key and channel the test uses must start with [`Self::prefix`]; build them with
/// [`Self::key`] and [`Self::channel`], or pass [`Self::name`] where a component derives its own
/// names (a config-sync namespace or topic, an event-bus channel). [`Self::cleanup`] deletes the
/// namespace's keys and reports failures; dropping the guard does the same on a separate thread
/// and logs failures instead.
#[derive(Debug)]
pub struct RedisNamespace {
    url: String,
    prefix: String,
    ownership: Ownership,
}

impl RedisNamespace {
    /// Redis URL of the shared server.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Key prefix, `t_<16 hex>:`.
    #[must_use]
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// The namespace as a plain identifier (`t_<16 hex>`), for components that build their own
    /// key or channel names from a namespace or topic.
    #[must_use]
    pub fn name(&self) -> &str {
        self.prefix.trim_end_matches(':')
    }

    /// A key inside the namespace.
    #[must_use]
    pub fn key(&self, key: &str) -> String {
        format!("{}{key}", self.prefix)
    }

    /// A pub/sub channel inside the namespace.
    #[must_use]
    pub fn channel(&self, channel: &str) -> String {
        format!("{}{channel}", self.prefix)
    }

    /// Deletes every key of the namespace now. Returns how many were deleted.
    ///
    /// # Panics
    ///
    /// Panics when Redis is unreachable or a command fails.
    pub async fn cleanup(mut self) -> usize {
        // Disarm only after the namespace was cleaned: cancelled or failed, `Drop` retries.
        let deleted = delete_prefix(&self.url, &self.prefix)
            .await
            .unwrap_or_else(|error| {
                panic!("failed to clean Redis namespace {}: {error}", self.prefix)
            });
        self.ownership = Ownership::Released;
        deleted
    }
}

impl Drop for RedisNamespace {
    fn drop(&mut self) {
        if self.ownership == Ownership::Released {
            return;
        }
        let url = self.url.clone();
        let prefix = self.prefix.clone();
        blocking_cleanup(
            &format!("Redis namespace {prefix}"),
            CLEANUP_TIMEOUT,
            async move { delete_prefix(&url, &prefix).await.map(|_| ()) },
        );
    }
}

/// `SCAN MATCH <prefix>*` + `DEL`. The prefix contains only `[a-z0-9_:]`, so it needs no glob
/// escaping.
async fn delete_prefix(url: &str, prefix: &str) -> Result<usize, String> {
    let client = redis::Client::open(url).map_err(|error| error.to_string())?;
    let mut connection = client
        .get_multiplexed_async_connection()
        .await
        .map_err(|error| error.to_string())?;
    let mut cursor: u64 = 0;
    let mut deleted = 0;
    loop {
        // Raw bytes: a key in the namespace need not be valid UTF-8.
        let (next, keys): (u64, Vec<Vec<u8>>) = redis::cmd("SCAN")
            .arg(cursor)
            .arg("MATCH")
            .arg(format!("{prefix}*"))
            .arg("COUNT")
            .arg(500)
            .query_async(&mut connection)
            .await
            .map_err(|error| error.to_string())?;
        if !keys.is_empty() {
            let removed: usize = redis::cmd("DEL")
                .arg(&keys)
                .query_async(&mut connection)
                .await
                .map_err(|error| error.to_string())?;
            deleted += removed;
        }
        if next == 0 {
            return Ok(deleted);
        }
        cursor = next;
    }
}

/// A dedicated Redis container: not shared, removed when dropped (best effort, on a separate
/// thread). It publishes only on `127.0.0.1` and carries the Forge label, so
/// [`crate::docker::remove_test_containers`] reclaims one a crashed test left behind.
struct DedicatedContainer {
    id: String,
}

impl Drop for DedicatedContainer {
    fn drop(&mut self) {
        let id = self.id.clone();
        blocking_cleanup(
            &format!("dedicated test container {id}"),
            CLEANUP_TIMEOUT,
            async move {
                let docker = crate::docker::docker().await;
                crate::docker::remove_by_id(&docker, &id).await;
                Ok(())
            },
        );
    }
}

/// A Redis container owned by one test, for outage tests that stop and restart it.
pub struct IsolatedRedisTestContainer {
    url: String,
    container: DedicatedContainer,
}

impl IsolatedRedisTestContainer {
    /// Starts a dedicated Redis server on a fixed loopback host port, so the URL survives
    /// [`Self::stop`] and [`Self::restart`].
    ///
    /// # Panics
    ///
    /// Panics when no port can be bound after a few attempts, or Redis does not become ready.
    pub async fn start() -> Self {
        // The host port is chosen before Docker binds it, so another process can take it in
        // between; pick a new one and retry a bounded number of times.
        let mut attempt = 0;
        let (id, host_port) = loop {
            attempt += 1;
            let host_port = std::net::TcpListener::bind(("127.0.0.1", 0))
                .and_then(|listener| listener.local_addr())
                .expect("reserve a Redis test host port")
                .port();
            match start_dedicated("redis", REDIS_TAG, &[], REDIS_PORT, Some(host_port)).await {
                Ok(started) => break started,
                Err(error) if attempt < 5 => {
                    tracing::warn!(%error, host_port, "dedicated Redis start failed; retrying");
                }
                Err(error) => panic!("failed to start dedicated Redis test container: {error}"),
            }
        };
        let container = DedicatedContainer { id };
        let url = redis_url(host_port);
        wait_for_redis(&url, "dedicated Redis test container").await;
        Self { url, container }
    }

    /// Redis URL.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Stops Redis immediately to simulate an outage.
    ///
    /// # Panics
    ///
    /// Panics when the container runtime fails to stop it.
    pub async fn stop(&self) {
        let options = bollard::query_parameters::StopContainerOptionsBuilder::default()
            .t(0)
            .build();
        crate::docker::docker()
            .await
            .stop_container(&self.container.id, Some(options))
            .await
            .expect("failed to stop Redis test container");
    }

    /// Restarts Redis after [`Self::stop`] and waits until it answers `PING`. The host port is
    /// not reserved while stopped, so another process may take it in rare cases; the restart then
    /// fails with Docker's port error.
    ///
    /// # Panics
    ///
    /// Panics when the restart or readiness fails.
    pub async fn restart(&self) {
        crate::docker::docker()
            .await
            .start_container(&self.container.id, None)
            .await
            .expect("failed to restart Redis test container");
        wait_for_redis(&self.url, "restarted Redis test container").await;
    }
}

/// Dedicated Redis container that requires a caller-provided password.
///
/// Authentication is process-wide Redis state, so this fixture is never shared. The exposed base
/// URL never contains the password. Removed when dropped; loopback only; carries the Forge label.
pub struct AuthenticatedRedisTestContainer {
    base_url: String,
    _container: DedicatedContainer,
}

impl AuthenticatedRedisTestContainer {
    /// Starts a dedicated Redis server that requires `password`.
    ///
    /// # Panics
    ///
    /// Panics when the container cannot be started, the credential URL is invalid, or Redis does
    /// not become ready before the timeout.
    pub async fn start(password: &str) -> Self {
        let (id, port) = start_dedicated(
            "redis",
            REDIS_TAG,
            &["redis-server", "--requirepass", password],
            REDIS_PORT,
            None,
        )
        .await
        .unwrap_or_else(|error| {
            panic!("failed to start authenticated Redis test container: {error}")
        });
        let container = DedicatedContainer { id };
        let base_url = redis_url(port);
        let credential_url = url_with_credentials(
            &base_url,
            None,
            Some(password),
            "authenticated Redis test container base URL",
        )
        .expect("authenticated Redis test URL should accept credentials");
        wait_for_redis(
            credential_url.as_str(),
            "authenticated Redis test container",
        )
        .await;
        Self {
            base_url,
            _container: container,
        }
    }

    /// Redis base URL without userinfo.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }
}

async fn wait_for_redis(url: &str, context: &str) {
    let ready = wait_until(
        Duration::from_secs(90),
        Duration::from_millis(250),
        // Each attempt is bounded too, so a hung connection cannot outlive the overall wait.
        || async {
            tokio::time::timeout(Duration::from_secs(5), ping(url))
                .await
                .is_ok_and(|pinged| pinged.is_ok())
        },
    )
    .await;
    assert!(ready, "{context} did not answer PING before timeout");
}

/// The shared server's ACL, checked on a dedicated server with the same command line, so the
/// commands that must be refused can be tried without risk to the shared one.
#[cfg(test)]
mod tests {
    use super::*;

    async fn query(
        connection: &mut redis::aio::MultiplexedConnection,
        command: &redis::Cmd,
    ) -> Result<redis::Value, String> {
        command
            .query_async::<redis::Value>(connection)
            .await
            .map_err(|error| error.to_string())
    }

    #[tokio::test]
    async fn the_shared_acl_allows_what_forge_uses_and_refuses_the_rest() {
        let cmd = service_spec().cmd;
        let cmd: Vec<&str> = cmd.iter().map(String::as_str).collect();
        let (id, port) = start_dedicated("redis", REDIS_TAG, &cmd, REDIS_PORT, None)
            .await
            .expect("dedicated Redis");
        let _container = DedicatedContainer { id };
        let url = redis_url(port);
        wait_for_redis(&url, "ACL test Redis").await;
        let mut connection = redis::Client::open(url.as_str())
            .expect("client")
            .get_multiplexed_async_connection()
            .await
            .expect("connection");
        let allowed = [
            redis::cmd("PING"),
            redis::cmd("SET").arg("t_acl:key").arg("1").to_owned(),
            redis::cmd("GET").arg("t_acl:key").to_owned(),
            redis::cmd("EXPIRE").arg("t_acl:key").arg(60).to_owned(),
            redis::cmd("INCR").arg("t_acl:counter").to_owned(),
            redis::cmd("EVAL").arg("return 1").arg(0).to_owned(),
            redis::cmd("SCRIPT").arg("LOAD").arg("return 1").to_owned(),
            redis::cmd("PUBLISH")
                .arg("t_acl:channel")
                .arg("x")
                .to_owned(),
            redis::cmd("SCAN")
                .arg(0)
                .arg("MATCH")
                .arg("t_acl:*")
                .to_owned(),
            redis::cmd("EXISTS").arg("t_acl:key").to_owned(),
            redis::cmd("DEL").arg("t_acl:key").to_owned(),
            redis::cmd("CLIENT")
                .arg("SETNAME")
                .arg("acl-test")
                .to_owned(),
        ];
        for command in &allowed {
            query(&mut connection, command)
                .await
                .unwrap_or_else(|error| {
                    panic!("{:?} allowed: {error}", command.args_iter().next())
                });
        }
        let refused = [
            redis::cmd("FLUSHALL"),
            redis::cmd("FLUSHDB"),
            redis::cmd("KEYS").arg("*").to_owned(),
            redis::cmd("CONFIG")
                .arg("SET")
                .arg("maxmemory")
                .arg("1")
                .to_owned(),
            redis::cmd("CONFIG").arg("GET").arg("maxmemory").to_owned(),
            // `DEBUG` is also disabled by the server's own default; `SORT` stands in for the rest
            // of `@dangerous`.
            redis::cmd("SORT").arg("t_acl:list").to_owned(),
            redis::cmd("MONITOR"),
            redis::cmd("SWAPDB").arg(0).arg(1).to_owned(),
            redis::cmd("SCRIPT").arg("FLUSH").to_owned(),
            redis::cmd("SCRIPT").arg("DEBUG").arg("NO").to_owned(),
            redis::cmd("FUNCTION").arg("FLUSH").to_owned(),
            redis::cmd("CLIENT").arg("KILL").arg("ID").arg(1).to_owned(),
            redis::cmd("ACL")
                .arg("SETUSER")
                .arg("intruder")
                .arg("on")
                .to_owned(),
            redis::cmd("SHUTDOWN").arg("NOSAVE").to_owned(),
        ];
        for command in &refused {
            let error = query(&mut connection, command).await.expect_err("refused");
            assert!(error.to_ascii_uppercase().contains("NOPERM"), "{error}");
        }
        ping(&url)
            .await
            .expect("still serving after every refused command");
    }
}
