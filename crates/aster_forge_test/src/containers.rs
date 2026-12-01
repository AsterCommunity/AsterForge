//! Docker-labelled test containers.
//!
//! Docker's own state is the only source of truth: a container's identity, configuration, declared
//! host ports and owner live in its labels, and no registry or state file records ownership.
//!
//! - **Shared** containers are reused across processes and checkouts of one suite. A process
//!   holds the suite's per-service file lock only while it ensures that one healthy container
//!   exists; every other container in that slot is removed and a broken one is recreated.
//! - **Dedicated** containers belong to one process, carry its owner identity, and are removed
//!   by their RAII guard or, after a crash, by any later reaper that proves the owner is gone.
#![cfg_attr(
    not(any(feature = "redis-core", feature = "database-core", feature = "smtp")),
    expect(
        dead_code,
        reason = "the docker feature alone enables suite cleanup but no service that ensures containers"
    )
)]

use crate::state::{ContainerStateLock, process_is_running};
use crate::suite::TestContainerSuite;
use bollard::Docker;
use bollard::errors::Error as DockerError;
use bollard::models::{
    ContainerCreateBody, ContainerSummary, ContainerSummaryStateEnum, HostConfig, PortBinding,
};
use bollard::query_parameters::{
    CreateContainerOptions, CreateImageOptions, ListContainersOptions, LogsOptions,
    RemoveContainerOptions,
};
use futures::StreamExt;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::future::Future;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LABEL_PREFIX: &str = "com.astercosm.forge.container.";
pub(crate) const SCHEMA_LABEL: &str = "com.astercosm.forge.container.schema";
pub(crate) const SUITE_LABEL: &str = "com.astercosm.forge.container.suite";
pub(crate) const CHECKOUT_LABEL: &str = "com.astercosm.forge.container.checkout";
pub(crate) const SERVICE_LABEL: &str = "com.astercosm.forge.container.service";
pub(crate) const FINGERPRINT_LABEL: &str = "com.astercosm.forge.container.fingerprint";
pub(crate) const KIND_LABEL: &str = "com.astercosm.forge.container.kind";
pub(crate) const OWNER_SCOPE_LABEL: &str = "com.astercosm.forge.container.owner-scope";
pub(crate) const OWNER_PID_LABEL: &str = "com.astercosm.forge.container.owner-pid";
pub(crate) const OWNER_NONCE_LABEL: &str = "com.astercosm.forge.container.owner-nonce";
/// Version of the label contract itself; bump it whenever a label's meaning changes.
pub(crate) const LABEL_SCHEMA: &str = "1";
pub(crate) const SHARED_KIND: &str = "shared";
pub(crate) const DEDICATED_KIND: &str = "dedicated";

/// Age after which a stopped shared container with an outdated configuration is reclaimed.
pub(crate) const STALE_CONTAINER_TTL: Duration = Duration::from_hours(24);
/// Total probe budget before a reused container is declared broken and recreated.
pub(crate) const REUSED_PROBE_BUDGET: Duration = Duration::from_secs(20);
const FRESH_PROBE_BUDGET: Duration = Duration::from_mins(2);
const PROBE_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_INTERVAL: Duration = Duration::from_millis(250);
const CREATE_ATTEMPTS: usize = 3;
#[cfg(feature = "redis-core")]
const DROP_CLEANUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Configuration of one containerized service. Everything here feeds the fingerprint label.
pub(crate) struct ContainerSpec {
    pub(crate) service: &'static str,
    pub(crate) image: &'static str,
    pub(crate) tag: &'static str,
    pub(crate) env: Vec<String>,
    pub(crate) cmd: Vec<String>,
    pub(crate) ports: &'static [u16],
    pub(crate) shm_size: Option<i64>,
}

impl ContainerSpec {
    pub(crate) fn fingerprint(&self) -> String {
        let canonical = format!(
            "{LABEL_SCHEMA}\n{}:{}\n{:?}\n{:?}\n{:?}\n{:?}",
            self.image, self.tag, self.env, self.cmd, self.ports, self.shm_size
        );
        Sha256::digest(canonical.as_bytes()).iter().take(16).fold(
            String::with_capacity(32),
            |mut hex, byte| {
                use std::fmt::Write;
                let _ = write!(hex, "{byte:02x}");
                hex
            },
        )
    }
}

/// Host ports at which a container publishes its service ports on `127.0.0.1`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Endpoint(Vec<(u16, u16)>);

impl Endpoint {
    /// Returns the host port published for `container_port`.
    ///
    /// # Panics
    ///
    /// Panics when the spec did not declare `container_port`.
    pub(crate) fn host_port(&self, container_port: u16) -> u16 {
        self.0
            .iter()
            .find_map(|(declared, host)| (*declared == container_port).then_some(*host))
            .unwrap_or_else(|| panic!("container port {container_port} is not published"))
    }
}

/// Docker client used by every container operation in this crate.
///
/// # Panics
///
/// Panics when `DOCKER_HOST` or the local Docker socket cannot be used.
pub(crate) fn docker() -> Docker {
    if let Some(host) = std::env::var("DOCKER_HOST")
        .ok()
        .filter(|host| !docker_host_is_local(host))
    {
        panic!(
            "test containers publish their ports on 127.0.0.1 and need a local Docker daemon; \
             DOCKER_HOST={host} is not local"
        );
    }
    connect()
        .unwrap_or_else(|error| panic!("failed to connect to Docker for test containers: {error}"))
}

/// Whether a `DOCKER_HOST` value reaches a daemon on this machine, whose loopback-published ports
/// the probes can connect to: a Unix socket, a named pipe, or TCP/HTTP on a loopback address.
pub(crate) fn docker_host_is_local(host: &str) -> bool {
    if host.starts_with("unix://") || host.starts_with("npipe://") {
        return true;
    }
    let Some(rest) = ["tcp://", "http://", "https://"]
        .iter()
        .find_map(|scheme| host.strip_prefix(scheme))
    else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or_default();
    let address = authority
        .rsplit_once(':')
        .map_or(authority, |(address, _port)| address);
    matches!(address, "localhost" | "127.0.0.1" | "[::1]")
}

/// Connects through `DOCKER_HOST`, the default socket, or Docker Desktop's per-user socket.
fn connect() -> Result<Docker, DockerError> {
    #[cfg(unix)]
    if std::env::var_os("DOCKER_HOST").is_none()
        && !std::path::Path::new("/var/run/docker.sock").exists()
        && let Some(socket) = std::env::var_os("HOME")
            .map(|home| std::path::PathBuf::from(home).join(".docker/run/docker.sock"))
            .filter(|socket| socket.exists())
    {
        return Docker::connect_with_unix(
            &socket.to_string_lossy(),
            120,
            bollard::API_DEFAULT_VERSION,
        );
    }
    Docker::connect_with_defaults()
}

/// A shared container that passed its health check. Dropping it leaves the container running.
pub(crate) struct SharedContainer {
    pub(crate) id: String,
    pub(crate) endpoint: Endpoint,
}

/// Ensures exactly one healthy shared container exists for `spec` in this suite checkout.
///
/// The suite's per-service file lock serializes this step across processes. It guards only the
/// idempotent "make one healthy container exist" step and stores nothing.
pub(crate) async fn ensure_shared<P, F>(
    suite: &TestContainerSuite,
    spec: &ContainerSpec,
    probe: P,
) -> SharedContainer
where
    P: Fn(Endpoint) -> F,
    F: Future<Output = bool>,
{
    let _slot =
        ContainerStateLock::acquire_async(suite, &format!("container-{}", spec.service)).await;
    let docker = docker();
    let fingerprint = spec.fingerprint();
    reclaim_stale_shared(
        &docker,
        suite.name(),
        spec.service,
        &fingerprint,
        STALE_CONTAINER_TTL,
    )
    .await;
    reclaim_orphaned_dedicated(&docker).await;

    let mut slot = list(
        &docker,
        &[
            (SUITE_LABEL, suite.name()),
            (CHECKOUT_LABEL, suite.instance()),
            (SERVICE_LABEL, spec.service),
            (KIND_LABEL, SHARED_KIND),
        ],
    )
    .await;
    slot.sort_by_key(|container| std::cmp::Reverse(container.created.unwrap_or_default()));
    let mut reused = None;
    for container in slot {
        let id = container.id.clone().unwrap_or_default();
        if reused.is_none()
            && let Some(endpoint) = healthy_endpoint(&container, spec, &fingerprint)
            && probe_within(REUSED_PROBE_BUDGET, || probe(endpoint.clone())).await
        {
            reused = Some(SharedContainer { id, endpoint });
            continue;
        }
        tracing::info!(container = %id, service = spec.service, "replacing shared test container");
        remove(&docker, &id, true).await;
    }
    if let Some(container) = reused {
        tracing::debug!(container = %container.id, service = spec.service, "reusing shared test container");
        return container;
    }

    let labels = vec![
        (SUITE_LABEL, suite.name().to_owned()),
        (CHECKOUT_LABEL, suite.instance().to_owned()),
        (KIND_LABEL, SHARED_KIND.to_owned()),
        (FINGERPRINT_LABEL, fingerprint),
    ];
    let name_scope = format!("{}-{}", suite.name(), suite.instance());
    let (id, endpoint) = create_started(&docker, spec, &name_scope, labels).await;
    if !probe_within(FRESH_PROBE_BUDGET, || probe(endpoint.clone())).await {
        let logs = log_tail(&docker, &id).await;
        remove(&docker, &id, true).await;
        panic!(
            "fresh {} test container failed its readiness probe; log tail:\n{logs}",
            spec.service
        );
    }
    tracing::debug!(container = %id, service = spec.service, "created shared test container");
    SharedContainer { id, endpoint }
}

/// Container owned by this process and removed when the guard ends.
///
/// [`Self::cleanup`] is the primary path and reports failures. `Drop` is the fallback: it removes
/// the container on a helper thread with its own runtime and a bounded wait, logs failures through
/// `tracing`, and never panics. A crashed owner's container is reclaimed by the next reaper.
#[cfg(feature = "redis-core")]
pub(crate) struct DedicatedContainer {
    docker: Docker,
    id: Option<String>,
    pub(crate) endpoint: Endpoint,
}

#[cfg(feature = "redis-core")]
impl DedicatedContainer {
    /// Creates, starts and probes a container owned by the current process.
    ///
    /// # Panics
    ///
    /// Panics when Docker fails or the service does not pass its readiness probe; the container is
    /// removed before the panic propagates.
    pub(crate) async fn start<P, F>(spec: &ContainerSpec, probe: P) -> Self
    where
        P: Fn(Endpoint) -> F,
        F: Future<Output = bool>,
    {
        let docker = docker();
        reclaim_orphaned_dedicated(&docker).await;
        let owner = OwnerIdentity::current();
        let labels = vec![
            (KIND_LABEL, DEDICATED_KIND.to_owned()),
            (
                OWNER_SCOPE_LABEL,
                owner.scope.clone().unwrap_or_else(|| "unknown".to_owned()),
            ),
            (OWNER_PID_LABEL, owner.pid.to_string()),
            (OWNER_NONCE_LABEL, owner.nonce.clone()),
        ];
        let name_scope = format!("dedicated-{}", owner.pid);
        let (id, endpoint) = create_started(&docker, spec, &name_scope, labels).await;
        let container = Self {
            docker,
            id: Some(id),
            endpoint,
        };
        if !probe_within(FRESH_PROBE_BUDGET, || probe(container.endpoint.clone())).await {
            let logs = log_tail(&container.docker, container.id()).await;
            panic!(
                "dedicated {} test container failed its readiness probe; log tail:\n{logs}",
                spec.service
            );
        }
        container
    }

    pub(crate) fn id(&self) -> &str {
        self.id.as_deref().unwrap_or_default()
    }

    /// Removes the container and waits for Docker to confirm it.
    ///
    /// # Panics
    ///
    /// Panics when Docker fails to remove the container; `Drop` then retries best-effort.
    pub(crate) async fn cleanup(mut self) {
        if let Some(id) = self.id.as_deref() {
            remove(&self.docker, id, true).await;
        }
        self.id = None;
    }
}

#[cfg(feature = "redis-core")]
impl Drop for DedicatedContainer {
    fn drop(&mut self) {
        let Some(id) = self.id.take() else {
            return;
        };
        let target = id.clone();
        run_detached(
            DROP_CLEANUP_TIMEOUT,
            "dedicated test container drop",
            async move { try_remove(&connect()?, &target, true).await.map(drop) },
        );
        tracing::debug!(container = %id, "dedicated test container dropped");
    }
}

/// Runs a Docker cleanup future on a helper thread with its own runtime, waiting at most `timeout`.
///
/// This works from synchronous code and from inside any Tokio runtime flavor, because it never
/// blocks on the caller's runtime. Failures and timeouts are logged, never raised.
#[cfg(feature = "redis-core")]
pub(crate) fn run_detached<F>(timeout: Duration, context: &'static str, cleanup: F)
where
    F: Future<Output = Result<(), DockerError>> + Send + 'static,
{
    let (sender, receiver) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("forge-test-cleanup".to_owned())
        .spawn(move || {
            let outcome = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(async {
                    tokio::time::timeout(timeout, cleanup)
                        .await
                        .map_err(|_| "timed out".to_owned())
                        .and_then(|result| result.map_err(|error| error.to_string()))
                }),
                Err(error) => Err(error.to_string()),
            };
            let _ = sender.send(outcome);
        });
    if let Err(error) = spawned {
        tracing::warn!(context, %error, "failed to spawn test cleanup thread");
        return;
    }
    match receiver.recv_timeout(timeout + Duration::from_secs(1)) {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(context, %error, "test container cleanup failed"),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            tracing::warn!(context, "test container cleanup did not finish in time");
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            tracing::warn!(context, "test container cleanup thread panicked");
        }
    }
}

/// Removes every Forge-labelled shared container of `suite`, across all checkouts.
pub(crate) async fn remove_suite_containers(suite_name: &str) -> usize {
    let docker = docker();
    let containers = list(&docker, &[(SUITE_LABEL, suite_name)]).await;
    for container in &containers {
        remove(&docker, container.id.as_deref().unwrap_or_default(), true).await;
    }
    containers.len()
}

/// Removes stopped shared containers of `suite_name` whose configuration is outdated and whose
/// age reached `ttl`. Running containers are skipped: Docker refuses a non-forced removal, so a
/// container that another checkout still uses is never pulled away from it.
pub(crate) async fn reclaim_stale_shared(
    docker: &Docker,
    suite_name: &str,
    service: &str,
    fingerprint: &str,
    ttl: Duration,
) -> usize {
    let now = unix_now();
    let mut removed = 0;
    for container in list(
        docker,
        &[(SUITE_LABEL, suite_name), (KIND_LABEL, SHARED_KIND)],
    )
    .await
    {
        let labels = container.labels.unwrap_or_default();
        let created = container.created.unwrap_or(i64::MAX);
        if is_stale(&labels, service, fingerprint)
            && is_past_ttl(created, now, ttl)
            && let Some(id) = container.id
            && matches!(try_remove(docker, &id, false).await, Ok(true))
        {
            tracing::info!(container = %id, "reclaimed stale test container");
            removed += 1;
        }
    }
    removed
}

/// Removes dedicated containers whose owner process provably no longer exists.
pub(crate) async fn reclaim_orphaned_dedicated(docker: &Docker) -> usize {
    let current = OwnerIdentity::current();
    let mut removed = 0;
    for container in list(docker, &[(KIND_LABEL, DEDICATED_KIND)]).await {
        let labels = container.labels.unwrap_or_default();
        if owner_is_gone(&labels, &current, process_is_running)
            && let Some(id) = container.id
        {
            match try_remove(docker, &id, true).await {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    tracing::warn!(container = %id, %error, "failed to reclaim orphaned test container");
                    continue;
                }
            }
            tracing::info!(container = %id, "reclaimed orphaned dedicated test container");
            removed += 1;
        }
    }
    removed
}

pub(crate) fn is_stale(labels: &HashMap<String, String>, service: &str, fingerprint: &str) -> bool {
    let label = |key: &str| labels.get(key).map(String::as_str);
    label(SCHEMA_LABEL) != Some(LABEL_SCHEMA)
        || (label(SERVICE_LABEL) == Some(service) && label(FINGERPRINT_LABEL) != Some(fingerprint))
}

pub(crate) fn is_past_ttl(created: i64, now: i64, ttl: Duration) -> bool {
    let ttl = i64::try_from(ttl.as_secs()).unwrap_or(i64::MAX);
    now.checked_sub(created).is_some_and(|age| age >= ttl)
}

/// Identity of the current process, stored in a dedicated container's owner labels.
#[derive(Clone, Debug)]
pub(crate) struct OwnerIdentity {
    /// Host and PID namespace in which `pid` is meaningful; `None` when it cannot be determined.
    pub(crate) scope: Option<String>,
    pub(crate) pid: u32,
    pub(crate) nonce: String,
}

impl OwnerIdentity {
    pub(crate) fn current() -> Self {
        static NONCE: OnceLock<String> = OnceLock::new();
        Self {
            scope: owner_scope(),
            pid: std::process::id(),
            nonce: NONCE.get_or_init(unique_suffix).clone(),
        }
    }
}

/// The owner is gone only with proof: the same host and PID namespace as this process, and either
/// its pid is not running or the pid is this process under a different per-process nonce (pid
/// reuse). Unparseable, foreign or undeterminable owners are never judged.
pub(crate) fn owner_is_gone(
    labels: &HashMap<String, String>,
    current: &OwnerIdentity,
    is_running: impl Fn(u32) -> bool,
) -> bool {
    let (Some(scope), Some(pid), Some(nonce)) = (
        labels.get(OWNER_SCOPE_LABEL),
        labels
            .get(OWNER_PID_LABEL)
            .and_then(|pid| pid.parse::<u32>().ok()),
        labels.get(OWNER_NONCE_LABEL),
    ) else {
        return false;
    };
    if labels.get(SCHEMA_LABEL).map(String::as_str) != Some(LABEL_SCHEMA)
        || current.scope.as_ref() != Some(scope)
    {
        return false;
    }
    if pid == current.pid {
        return *nonce != current.nonce;
    }
    !is_running(pid)
}

fn healthy_endpoint(
    container: &ContainerSummary,
    spec: &ContainerSpec,
    fingerprint: &str,
) -> Option<Endpoint> {
    let labels = container.labels.as_ref()?;
    let label = |key: &str| labels.get(key).map(String::as_str);
    if label(SCHEMA_LABEL) != Some(LABEL_SCHEMA)
        || label(FINGERPRINT_LABEL) != Some(fingerprint)
        || container.state != Some(ContainerSummaryStateEnum::RUNNING)
    {
        return None;
    }
    let published = container.ports.as_deref().unwrap_or_default();
    let mut endpoint = Vec::with_capacity(spec.ports.len());
    for &port in spec.ports {
        let declared = label(&port_label(port))?.parse::<u16>().ok()?;
        published
            .iter()
            .any(|binding| {
                binding.private_port == port
                    && binding.public_port == Some(declared)
                    && matches!(binding.ip.as_deref(), Some("127.0.0.1" | "0.0.0.0") | None)
            })
            .then_some(())?;
        endpoint.push((port, declared));
    }
    Some(Endpoint(endpoint))
}

pub(crate) fn port_label(container_port: u16) -> String {
    format!("{LABEL_PREFIX}port.{container_port}")
}

/// Retries `probe` until it passes; `budget` is a hard deadline for the whole round, including an
/// attempt still in flight, so a late success never extends the time the slot lock is held.
pub(crate) async fn probe_within<P, F>(budget: Duration, probe: P) -> bool
where
    P: Fn() -> F,
    F: Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + budget;
    let attempts = crate::wait::wait_until(budget, PROBE_INTERVAL, || async {
        let passed = tokio::time::timeout(PROBE_ATTEMPT_TIMEOUT, probe())
            .await
            .unwrap_or(false);
        // A success that lands on or after the deadline does not count.
        passed && tokio::time::Instant::now() < deadline
    });
    tokio::time::timeout(budget, attempts)
        .await
        .unwrap_or(false)
}

/// Creates and starts a labelled container on fresh loopback host ports.
///
/// A start failure (for example a host port taken in the meantime, or a stale network endpoint
/// that still holds the old name) removes the attempt and retries under a new name and ports.
async fn create_started(
    docker: &Docker,
    spec: &ContainerSpec,
    name_scope: &str,
    extra_labels: Vec<(&'static str, String)>,
) -> (String, Endpoint) {
    let mut last_error = None;
    for _ in 0..CREATE_ATTEMPTS {
        let endpoint = Endpoint(
            spec.ports
                .iter()
                .map(|&port| (port, reserve_loopback_port()))
                .collect(),
        );
        let mut labels: HashMap<String, String> = HashMap::from([
            (SCHEMA_LABEL.to_owned(), LABEL_SCHEMA.to_owned()),
            (SERVICE_LABEL.to_owned(), spec.service.to_owned()),
        ]);
        labels.extend(
            extra_labels
                .iter()
                .map(|(key, value)| ((*key).to_owned(), value.clone())),
        );
        labels.extend(
            endpoint
                .0
                .iter()
                .map(|(port, host)| (port_label(*port), host.to_string())),
        );
        let body = ContainerCreateBody {
            image: Some(format!("{}:{}", spec.image, spec.tag)),
            env: Some(spec.env.clone()),
            cmd: (!spec.cmd.is_empty()).then(|| spec.cmd.clone()),
            exposed_ports: Some(
                spec.ports
                    .iter()
                    .map(|port| format!("{port}/tcp"))
                    .collect(),
            ),
            labels: Some(labels),
            host_config: Some(HostConfig {
                port_bindings: Some(
                    endpoint
                        .0
                        .iter()
                        .map(|(port, host)| {
                            let binding = PortBinding {
                                host_ip: Some("127.0.0.1".to_owned()),
                                host_port: Some(host.to_string()),
                            };
                            (format!("{port}/tcp"), Some(vec![binding]))
                        })
                        .collect(),
                ),
                shm_size: spec.shm_size,
                ..HostConfig::default()
            }),
            ..ContainerCreateBody::default()
        };
        let name = format!(
            "aster-test-{name_scope}-{}-{}",
            spec.service,
            unique_suffix()
        );
        let id = match create(docker, spec, &name, body).await {
            Ok(id) => id,
            Err(error) => {
                last_error = Some(error.to_string());
                continue;
            }
        };
        match docker.start_container(&id, None).await {
            Ok(()) => return (id, endpoint),
            Err(error) => {
                tracing::warn!(container = %name, %error, "test container failed to start; retrying");
                last_error = Some(error.to_string());
                remove(docker, &id, true).await;
            }
        }
    }
    panic!(
        "failed to start {} test container after {CREATE_ATTEMPTS} attempts: {}",
        spec.service,
        last_error.unwrap_or_default()
    );
}

pub(crate) async fn create(
    docker: &Docker,
    spec: &ContainerSpec,
    name: &str,
    body: ContainerCreateBody,
) -> Result<String, DockerError> {
    let options = || CreateContainerOptions {
        name: Some(name.to_owned()),
        ..CreateContainerOptions::default()
    };
    match docker.create_container(Some(options()), body.clone()).await {
        Ok(response) => Ok(response.id),
        Err(error) if status_code(&error) == Some(404) => {
            pull(docker, spec).await?;
            Ok(docker.create_container(Some(options()), body).await?.id)
        }
        Err(error) => Err(error),
    }
}

async fn pull(docker: &Docker, spec: &ContainerSpec) -> Result<(), DockerError> {
    let options = CreateImageOptions {
        from_image: Some(spec.image.to_owned()),
        tag: Some(spec.tag.to_owned()),
        ..CreateImageOptions::default()
    };
    let mut progress = docker.create_image(Some(options), None, None);
    while let Some(step) = progress.next().await {
        step?;
    }
    Ok(())
}

pub(crate) async fn list(docker: &Docker, labels: &[(&str, &str)]) -> Vec<ContainerSummary> {
    let filters = HashMap::from([(
        "label".to_owned(),
        labels
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>(),
    )]);
    docker
        .list_containers(Some(ListContainersOptions {
            all: true,
            filters: Some(filters),
            ..ListContainersOptions::default()
        }))
        .await
        .unwrap_or_else(|error| panic!("failed to list test containers: {error}"))
}

/// Removes a container. Returns whether this call removed it; a container that is already gone
/// is not an error, so concurrent reapers stay idempotent without double-counting.
pub(crate) async fn try_remove(
    docker: &Docker,
    id: &str,
    force: bool,
) -> Result<bool, DockerError> {
    let options = RemoveContainerOptions {
        force,
        v: true,
        ..RemoveContainerOptions::default()
    };
    match docker.remove_container(id, Some(options)).await {
        Ok(()) => Ok(true),
        Err(error) if status_code(&error) == Some(404) => Ok(false),
        Err(error) => Err(error),
    }
}

async fn remove(docker: &Docker, id: &str, force: bool) {
    if let Err(error) = try_remove(docker, id, force).await {
        panic!("failed to remove test container {id}: {error}");
    }
}

async fn log_tail(docker: &Docker, id: &str) -> String {
    let options = LogsOptions {
        stdout: true,
        stderr: true,
        tail: "50".to_owned(),
        ..LogsOptions::default()
    };
    let collect = docker
        .logs(id, Some(options))
        .filter_map(|line| async move { line.ok().map(|line| line.to_string()) })
        .collect::<String>();
    tokio::time::timeout(Duration::from_secs(5), collect)
        .await
        .unwrap_or_else(|_| "<log collection timed out>".to_owned())
}

pub(crate) fn status_code(error: &DockerError) -> Option<u16> {
    match error {
        DockerError::DockerResponseServerError { status_code, .. } => Some(*status_code),
        _ => None,
    }
}

pub(crate) fn reserve_loopback_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .and_then(|listener| listener.local_addr())
        .map_or_else(
            |error| panic!("failed to reserve a loopback port: {error}"),
            |address| address.port(),
        )
}

/// Name suffix unique per process (pid), call (sequence) and process start (clock).
pub(crate) fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    suffix(
        std::process::id(),
        nanos,
        COUNTER.fetch_add(1, Ordering::Relaxed),
    )
}

/// Encodes every input in its own field, so distinct inputs never produce the same suffix.
pub(crate) fn suffix(pid: u32, nanos: u32, sequence: u64) -> String {
    format!("{pid:x}-{nanos:x}-{sequence:x}")
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

/// Host name plus, on Linux, the PID namespace, so a process in another container with the same
/// host name is never compared by pid. `None` when the namespace cannot be read.
#[cfg(unix)]
fn owner_scope() -> Option<String> {
    let host = rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned();
    if cfg!(target_os = "linux") {
        let namespace = std::fs::read_link("/proc/self/ns/pid").ok()?;
        return Some(format!("{host}/{}", namespace.display()));
    }
    Some(host)
}

#[cfg(not(unix))]
fn owner_scope() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

#[cfg(test)]
mod tests;
