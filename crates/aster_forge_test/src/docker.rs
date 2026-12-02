//! Shared, ownerless service containers arbitrated by Docker name uniqueness.
//!
//! A service container is keyed by its service name plus a fingerprint of its whole
//! configuration (image, tag, command, environment, ports, shared memory). The key is the
//! container name, so a machine runs one container per service configuration no matter how many
//! checkouts, worktrees, products or test processes use it. There is no local lock or state
//! file: every process tries to create the same name, Docker lets exactly one succeed, and the
//! others get `409 Conflict` and reuse the winner's container.
//!
//! Before use, a container is health-checked: running, carrying the expected Forge labels, its
//! port published (read by container id), and answering a backend probe. Because other processes
//! and products may be using a shared container at any moment, only **deterministic** states
//! replace it (removed by id, then recreated): its configuration labels do not match, it is not
//! running (exited, dead, or created long ago and never started), or it runs without its port
//! published. A running container whose probe fails (a connection limit, crash recovery, an
//! overloaded host) is never removed: it is waited for a bounded time, then the ensure panics with
//! a diagnosis. A container that is still starting (younger than the startup grace) is waited for
//! too. Only containers that carry the Forge label are ever removed, and tests never remove a
//! shared container on their own: only the rules above, or [`remove_test_containers`], do.
//!
//! Only local Docker daemons are supported (the Unix socket, Docker Desktop, `OrbStack`, Colima,
//! or the Windows named pipe): published ports are reached on `127.0.0.1`.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bollard::Docker;
use bollard::errors::Error as DockerError;
use bollard::models::{
    ContainerCreateBody, ContainerInspectResponse, ContainerStateStatusEnum, HostConfig,
    PortBinding,
};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, ListContainersOptionsBuilder,
    LogsOptionsBuilder, RemoveContainerOptionsBuilder,
};
use futures::StreamExt;

/// Label present on every container Forge test support creates. Forge never touches a container
/// without it.
pub const MANAGED_LABEL: &str = "io.astercommunity.forge-test";
/// Label naming the service of a shared container.
pub const SERVICE_LABEL: &str = "io.astercommunity.forge-test.service";
/// Label carrying the configuration fingerprint of a shared container.
pub const FINGERPRINT_LABEL: &str = "io.astercommunity.forge-test.fingerprint";
/// Label carrying the creation time (Unix seconds) written by the creating process.
pub const CREATED_LABEL: &str = "io.astercommunity.forge-test.created";

/// Version of the container contract: naming, labels, which states replace a container, and what
/// the probes check. It is part of every fingerprint, so Forge versions with different rules use
/// different containers and never judge (or remove) each other's.
const CONTAINER_FORMAT: &str = "forge-test-container/2";
/// The patience of a normal ensure.
const DEFAULT_PATIENCE: Patience = Patience {
    startup_grace: Duration::from_mins(3),
    unresponsive: Duration::from_mins(2),
};
/// Readiness budget for a container this process created.
const READINESS_TIMEOUT: Duration = Duration::from_mins(3);
/// Bounded retries when starting a freshly created container fails (`OrbStack` can keep a stale
/// network endpoint for a removed name for a while).
const START_ATTEMPTS: u32 = 5;
/// Upper bound on one ensure, so contention or a misbehaving daemon ends in a clear panic
/// instead of a hang.
const ENSURE_TIMEOUT: Duration = Duration::from_mins(5);
/// Pause before re-inspecting after losing a create race: Docker reserves the name before the
/// winner's container becomes inspectable.
const CONTENTION_BACKOFF: Duration = Duration::from_millis(200);
/// Upper bound on one backend probe.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Boxed backend probe future: `Err` carries what failed, for diagnostics.
pub type ProbeFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

/// Configuration of one shared service container.
#[derive(Clone, Debug)]
pub struct ServiceSpec {
    /// Service name, part of the container name (`[a-z0-9-]`).
    pub service: &'static str,
    /// Image repository, for example `postgres`.
    pub image: &'static str,
    /// Image tag, for example `16`.
    pub tag: &'static str,
    /// Container command (arguments after the image entrypoint).
    pub cmd: Vec<String>,
    /// Environment, as `KEY=value`.
    pub env: Vec<String>,
    /// Container ports to publish on an ephemeral host port.
    pub ports: Vec<u16>,
    /// `/dev/shm` size in bytes.
    pub shm_size: Option<i64>,
    /// Backend readiness probe run against the published ports.
    pub probe: fn(ServiceEndpoint) -> ProbeFuture,
}

impl ServiceSpec {
    /// Stable fingerprint of everything that defines the container.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        let mut hash = Fnv64::new();
        hash.write(CONTAINER_FORMAT);
        hash.write(self.service);
        hash.write(self.image);
        hash.write(self.tag);
        for part in &self.cmd {
            hash.write(part);
        }
        hash.write("\0env");
        for part in &self.env {
            hash.write(part);
        }
        hash.write("\0ports");
        for port in &self.ports {
            hash.write(&port.to_string());
        }
        hash.write("\0shm");
        hash.write(&self.shm_size.unwrap_or_default().to_string());
        format!("{:012x}", hash.finish() & 0xffff_ffff_ffff)
    }

    /// Deterministic container name: the arbitration key.
    #[must_use]
    pub fn container_name(&self) -> String {
        format!("aster-forge-test-{}-{}", self.service, self.fingerprint())
    }
}

/// Address of a healthy shared container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceEndpoint {
    /// Docker container id.
    pub container_id: String,
    /// Container port to published host port.
    pub ports: HashMap<u16, u16>,
}

impl ServiceEndpoint {
    /// Host port published for `container_port`.
    ///
    /// # Panics
    ///
    /// Panics when the port is not part of the service spec.
    #[must_use]
    pub fn port(&self, container_port: u16) -> u16 {
        *self
            .ports
            .get(&container_port)
            .unwrap_or_else(|| panic!("container port {container_port} is not published"))
    }
}

/// How long an ensure waits on a container it did not create.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Patience {
    /// How long a container may take to start after its creator created it. Within it, every
    /// not-ready state is waited for.
    pub(crate) startup_grace: Duration,
    /// How long a running container whose probe fails is waited for before the ensure panics.
    pub(crate) unresponsive: Duration,
}

/// Health of an inspected container.
#[derive(Debug, PartialEq, Eq)]
enum Health {
    Healthy(ServiceEndpoint),
    /// Not usable yet (the reason), but young enough that another process may still be
    /// starting it.
    Starting(String),
    /// A deterministic state no waiting fixes: safe to remove and recreate.
    Replace(ReplaceReason),
    /// Running with its ports published, but the probe failed. Possibly transient and possibly
    /// serving other processes: waited for, never removed.
    Unresponsive(String),
}

/// Why a container is replaced.
#[derive(Debug, PartialEq, Eq)]
enum ReplaceReason {
    /// Its labels do not carry this configuration's service and fingerprint.
    ConfigurationMismatch,
    /// Exited, dead, being removed, or without a state.
    NotRunning(Option<ContainerStateStatusEnum>),
    /// Created longer than the startup grace ago and never started: its creator died.
    NeverStarted,
    /// Running past the startup grace without its port published.
    PortNotPublished,
}

impl std::fmt::Display for ReplaceReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ConfigurationMismatch => formatter.write_str("its configuration labels differ"),
            Self::NotRunning(status) => write!(formatter, "it is not running ({status:?})"),
            Self::NeverStarted => formatter.write_str("it was created but never started"),
            Self::PortNotPublished => formatter.write_str("it runs without its port published"),
        }
    }
}

/// Connects to the local Docker daemon and negotiates the API version.
///
/// # Panics
///
/// Panics when no local daemon is reachable.
pub async fn docker() -> Docker {
    let docker = Docker::connect_with_local_defaults()
        .unwrap_or_else(|error| panic!("cannot connect to the local Docker daemon: {error}"));
    docker
        .negotiate_version()
        .await
        .unwrap_or_else(|error| panic!("cannot negotiate the Docker API version: {error}"))
}

/// Ensures the shared container for `spec` exists and is healthy, and returns its endpoint.
///
/// Concurrent callers (threads or processes) converge on one container. A container in a
/// deterministic broken state is replaced; a running one that does not answer is waited for and
/// never removed (see the module docs).
///
/// # Panics
///
/// Panics when Docker is unreachable, a container with the name exists without Forge labels, a
/// freshly created container stays unhealthy, a running container does not answer its probe for
/// two minutes (with a diagnosis and its log tail), or contention does not settle.
pub async fn ensure_service(spec: &ServiceSpec) -> ServiceEndpoint {
    ensure_service_with(spec, DEFAULT_PATIENCE).await
}

pub(crate) async fn ensure_service_with(spec: &ServiceSpec, patience: Patience) -> ServiceEndpoint {
    // One absolute deadline for the whole ensure: version negotiation, every inspect, pull,
    // removal, start, readiness and the failure diagnostics. Hitting it cancels the operation.
    let deadline = tokio::time::Instant::now() + ENSURE_TIMEOUT;
    // The last state that kept the container from being usable, for the timeout diagnosis.
    let last_problem = std::sync::Mutex::new(None);
    let ensured = tokio::time::timeout_at(
        deadline,
        ensure_until(spec, patience, deadline, &last_problem),
    )
    .await;
    ensured.unwrap_or_else(|_| {
        let last = last_problem
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .unwrap_or_else(|| "none observed".to_owned());
        panic!(
            "shared test container {} did not settle within {ENSURE_TIMEOUT:?}; last problem: \
             {last}",
            spec.container_name()
        )
    })
}

async fn ensure_until(
    spec: &ServiceSpec,
    patience: Patience,
    deadline: tokio::time::Instant,
    last_problem: &std::sync::Mutex<Option<String>>,
) -> ServiceEndpoint {
    let docker = docker().await;
    let name = spec.container_name();
    let note = |problem: String| {
        *last_problem
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(problem);
    };
    let fingerprint = spec.fingerprint();
    // Since when the same running container has failed its probe.
    let mut unresponsive: Option<(String, tokio::time::Instant)> = None;
    loop {
        match docker.inspect_container(&name, None).await {
            Ok(inspect) => {
                let id = inspect.id.clone().unwrap_or_default();
                match health(spec, &fingerprint, &inspect, patience.startup_grace).await {
                    Health::Healthy(endpoint) => return endpoint,
                    Health::Starting(reason) => {
                        note(format!("{id} is starting: {reason}"));
                        unresponsive = None;
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                    Health::Replace(reason) => {
                        unresponsive = None;
                        tracing::warn!(
                            container = %name,
                            %reason,
                            "replacing a shared test container"
                        );
                        remove_by_id(&docker, &id).await;
                    }
                    Health::Unresponsive(problem) => {
                        note(format!("{id} does not answer: {problem}"));
                        let since = match &unresponsive {
                            Some((seen, since)) if *seen == id => *since,
                            _ => {
                                let now = tokio::time::Instant::now();
                                unresponsive = Some((id.clone(), now));
                                now
                            }
                        };
                        assert!(
                            since.elapsed() < patience.unresponsive,
                            "shared test container {name} ({id}) is running but has not \
                                 answered its probe for {:?}: {problem}. It is not removed: \
                                 other test processes may be using it, and the cause is usually \
                                 transient (a connection limit, crash recovery, an overloaded \
                                 host). If it is really broken, remove it between test runs with \
                                 `docker rm -f {name}` or `aster_forge_test::remove_test_containers()`. \
                                 Log tail:\n{}",
                            patience.unresponsive,
                            log_tail(&docker, &id).await
                        );
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            }
            Err(error) if status(&error) == Some(404) => {
                if let Some(endpoint) =
                    create_and_start(&docker, spec, &name, &fingerprint, deadline).await
                {
                    return endpoint;
                }
                tokio::time::sleep(CONTENTION_BACKOFF).await;
            }
            Err(error) => panic!("failed to inspect test container {name}: {error}"),
        }
    }
}

async fn health(
    spec: &ServiceSpec,
    fingerprint: &str,
    inspect: &ContainerInspectResponse,
    grace: Duration,
) -> Health {
    let name = spec.container_name();
    let labels = inspect
        .config
        .as_ref()
        .and_then(|config| config.labels.clone())
        .unwrap_or_default();
    assert!(
        labels.contains_key(MANAGED_LABEL),
        "a container named {name} exists without the {MANAGED_LABEL} label; Forge test support \
         never touches containers it did not create. Remove or rename it."
    );
    if labels.get(FINGERPRINT_LABEL).map(String::as_str) != Some(fingerprint)
        || labels.get(SERVICE_LABEL).map(String::as_str) != Some(spec.service)
    {
        return Health::Replace(ReplaceReason::ConfigurationMismatch);
    }
    let young = labels
        .get(CREATED_LABEL)
        .and_then(|created| created.parse::<u64>().ok())
        .is_some_and(|created| unix_now().saturating_sub(created) < grace.as_secs());
    let status = inspect.state.as_ref().and_then(|state| state.status);
    match status {
        Some(ContainerStateStatusEnum::RUNNING) => {}
        // Created by another process and not started yet.
        Some(ContainerStateStatusEnum::CREATED) if young => {
            return Health::Starting("created, not started yet".to_owned());
        }
        Some(ContainerStateStatusEnum::CREATED) => {
            return Health::Replace(ReplaceReason::NeverStarted);
        }
        // Transient states of a container that exists and may serve others again.
        Some(ContainerStateStatusEnum::RESTARTING | ContainerStateStatusEnum::PAUSED) => {
            let problem = format!("the container is {status:?}");
            return if young {
                Health::Starting(problem)
            } else {
                Health::Unresponsive(problem)
            };
        }
        _ => return Health::Replace(ReplaceReason::NotRunning(status)),
    }
    let Some(endpoint) = published_endpoint(spec, inspect) else {
        return if young {
            Health::Starting("its port is not published yet".to_owned())
        } else {
            Health::Replace(ReplaceReason::PortNotPublished)
        };
    };
    match probe(spec, endpoint.clone()).await {
        Ok(()) => Health::Healthy(endpoint),
        Err(problem) if young => Health::Starting(problem),
        Err(problem) => Health::Unresponsive(problem),
    }
}

/// Reads the published host ports from an inspection by container id.
fn published_endpoint(
    spec: &ServiceSpec,
    inspect: &ContainerInspectResponse,
) -> Option<ServiceEndpoint> {
    let bindings = inspect.network_settings.as_ref()?.ports.as_ref()?;
    let mut ports = HashMap::new();
    for port in &spec.ports {
        let host_port = bindings
            .get(&format!("{port}/tcp"))?
            .as_ref()?
            .iter()
            .find_map(|binding| binding.host_port.as_deref()?.parse::<u16>().ok())?;
        ports.insert(*port, host_port);
    }
    Some(ServiceEndpoint {
        container_id: inspect.id.clone()?,
        ports,
    })
}

/// One probe with a timeout.
async fn probe(spec: &ServiceSpec, endpoint: ServiceEndpoint) -> Result<(), String> {
    tokio::time::timeout(PROBE_TIMEOUT, (spec.probe)(endpoint))
        .await
        .unwrap_or_else(|_| Err(format!("no answer within {PROBE_TIMEOUT:?}")))
}

/// Creates and starts the container. Returns `None` when another process won the name (409) or
/// removed the container before it started, so the caller re-inspects.
async fn create_and_start(
    docker: &Docker,
    spec: &ServiceSpec,
    name: &str,
    fingerprint: &str,
    deadline: tokio::time::Instant,
) -> Option<ServiceEndpoint> {
    for attempt in 1..=START_ATTEMPTS {
        let id = match create(docker, spec, name, fingerprint).await {
            Created::Id(id) => id,
            Created::NameTaken => return None,
        };
        match docker.start_container(&id, None).await {
            Ok(()) => return Some(wait_until_healthy(docker, spec, &id, deadline).await),
            Err(error) if status(&error) == Some(404) => return None,
            Err(error) => {
                tracing::warn!(
                    container = %name,
                    attempt,
                    %error,
                    "starting a new shared test container failed; retrying"
                );
                remove_by_id(docker, &id).await;
                tokio::time::sleep(Duration::from_millis(500 * u64::from(attempt))).await;
            }
        }
    }
    panic!(
        "could not start test container {name} after {START_ATTEMPTS} attempts. If the error \
         mentions an existing network endpoint, the Docker daemon kept a stale endpoint for this \
         name (seen with OrbStack); restart the Docker daemon."
    )
}

enum Created {
    Id(String),
    NameTaken,
}

async fn create(docker: &Docker, spec: &ServiceSpec, name: &str, fingerprint: &str) -> Created {
    let options = CreateContainerOptionsBuilder::default().name(name).build();
    let mut pulled = false;
    loop {
        match docker
            .create_container(Some(options.clone()), create_body(spec, fingerprint))
            .await
        {
            Ok(response) => return Created::Id(response.id),
            Err(error) if status(&error) == Some(409) => return Created::NameTaken,
            Err(error) if status(&error) == Some(404) && !pulled => {
                pull(docker, spec).await;
                pulled = true;
            }
            Err(error) => panic!("failed to create test container {name}: {error}"),
        }
    }
}

fn create_body(spec: &ServiceSpec, fingerprint: &str) -> ContainerCreateBody {
    let labels = HashMap::from([
        (MANAGED_LABEL.to_owned(), "true".to_owned()),
        (SERVICE_LABEL.to_owned(), spec.service.to_owned()),
        (FINGERPRINT_LABEL.to_owned(), fingerprint.to_owned()),
        (CREATED_LABEL.to_owned(), unix_now().to_string()),
    ]);
    let port_bindings = spec
        .ports
        .iter()
        .map(|port| {
            (
                format!("{port}/tcp"),
                Some(vec![PortBinding {
                    host_ip: Some("127.0.0.1".to_owned()),
                    host_port: Some(String::new()),
                }]),
            )
        })
        .collect();
    ContainerCreateBody {
        image: Some(format!("{}:{}", spec.image, spec.tag)),
        cmd: (!spec.cmd.is_empty()).then(|| spec.cmd.clone()),
        env: Some(spec.env.clone()),
        labels: Some(labels),
        exposed_ports: Some(
            spec.ports
                .iter()
                .map(|port| format!("{port}/tcp"))
                .collect(),
        ),
        host_config: Some(HostConfig {
            port_bindings: Some(port_bindings),
            shm_size: spec.shm_size,
            ..Default::default()
        }),
        ..Default::default()
    }
}

async fn pull(docker: &Docker, spec: &ServiceSpec) {
    pull_image(docker, spec.image, spec.tag).await;
}

async fn pull_image(docker: &Docker, image: &str, tag: &str) {
    let options = CreateImageOptionsBuilder::default()
        .from_image(image)
        .tag(tag)
        .build();
    let mut progress = docker.create_image(Some(options), None, None);
    while let Some(step) = progress.next().await {
        if let Err(error) = step {
            panic!("failed to pull {image}:{tag}: {error}");
        }
    }
}

async fn wait_until_healthy(
    docker: &Docker,
    spec: &ServiceSpec,
    id: &str,
    ensure_deadline: tokio::time::Instant,
) -> ServiceEndpoint {
    let deadline = ensure_deadline.min(tokio::time::Instant::now() + READINESS_TIMEOUT);
    while tokio::time::Instant::now() < deadline {
        if let Ok(inspect) = docker.inspect_container(id, None).await
            && inspect
                .state
                .as_ref()
                .and_then(|state| state.running)
                .unwrap_or(false)
            && let Some(endpoint) = published_endpoint(spec, &inspect)
            && probe(spec, endpoint.clone()).await.is_ok()
        {
            return endpoint;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!(
        "freshly created test container {} did not become healthy in time; \
         log tail:\n{}",
        spec.container_name(),
        log_tail(docker, id).await
    )
}

/// Per-process cache of a service handle, bound to the container it was built for.
///
/// A lookup inspects the container by name: while it is the same container and running, the
/// cached handle is returned without probing the backend again. Otherwise (another process
/// replaced it, or it stopped) the container is ensured and the handle rebuilt for it, including
/// its one-time initialization.
#[cfg(any(
    feature = "postgres-core",
    feature = "mysql-core",
    feature = "redis-core",
    feature = "smtp",
    test
))]
pub(crate) struct ServiceCache<T> {
    slot: tokio::sync::Mutex<Option<(String, T)>>,
}

#[cfg(any(
    feature = "postgres-core",
    feature = "mysql-core",
    feature = "redis-core",
    feature = "smtp",
    test
))]
impl<T: Clone> ServiceCache<T> {
    pub(crate) const fn new() -> Self {
        Self {
            slot: tokio::sync::Mutex::const_new(None),
        }
    }

    pub(crate) async fn get<F, Fut>(&self, spec: &ServiceSpec, init: F) -> T
    where
        F: FnOnce(ServiceEndpoint) -> Fut,
        Fut: Future<Output = T>,
    {
        // Held across the ensure, so a slower caller cannot overwrite a newer container's handle
        // with one built from an endpoint it saw earlier.
        let mut slot = self.slot.lock().await;
        if let Some((container_id, handle)) = slot.as_ref()
            && running_as(&spec.container_name(), container_id).await
        {
            return handle.clone();
        }
        let endpoint = ensure_service(spec).await;
        if let Some((container_id, handle)) = slot.as_ref()
            && *container_id == endpoint.container_id
        {
            return handle.clone();
        }
        let container_id = endpoint.container_id.clone();
        let handle = init(endpoint).await;
        *slot = Some((container_id, handle.clone()));
        handle
    }
}

/// Whether the container named `name` is still the container `id` and running.
#[cfg(any(
    feature = "postgres-core",
    feature = "mysql-core",
    feature = "redis-core",
    feature = "smtp",
    test
))]
async fn running_as(name: &str, id: &str) -> bool {
    docker()
        .await
        .inspect_container(name, None)
        .await
        .is_ok_and(|inspect| {
            inspect.id.as_deref() == Some(id)
                && inspect.state.and_then(|state| state.running) == Some(true)
        })
}

/// Removes a container by id. Missing containers and removals already in progress are fine.
pub(crate) async fn remove_by_id(docker: &Docker, id: &str) {
    let options = RemoveContainerOptionsBuilder::default()
        .force(true)
        .v(true)
        .build();
    match docker.remove_container(id, Some(options)).await {
        Ok(()) => {}
        Err(error) if matches!(status(&error), Some(404 | 409)) => {}
        Err(error) => panic!("failed to remove test container {id}: {error}"),
    }
}

/// Starts a dedicated (unshared) container that publishes `container_port` on `127.0.0.1:host_port`
/// (an ephemeral port when `host_port` is `None`) and carries the Forge label, so
/// [`remove_test_containers`] reclaims one a crashed test left behind. Returns the container id
/// and the published host port. A failed start removes the container again.
///
/// # Errors
///
/// Returns the Docker error when the container cannot be created or started.
#[cfg(feature = "redis-core")]
pub(crate) async fn start_dedicated(
    image: &str,
    tag: &str,
    cmd: &[&str],
    container_port: u16,
    host_port: Option<u16>,
) -> Result<(String, u16), String> {
    let docker = docker().await;
    let name = format!(
        "aster-forge-test-dedicated-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..16]
    );
    let body = ContainerCreateBody {
        image: Some(format!("{image}:{tag}")),
        cmd: (!cmd.is_empty()).then(|| cmd.iter().map(|part| (*part).to_owned()).collect()),
        labels: Some(HashMap::from([
            (MANAGED_LABEL.to_owned(), "true".to_owned()),
            (CREATED_LABEL.to_owned(), unix_now().to_string()),
        ])),
        exposed_ports: Some(vec![format!("{container_port}/tcp")]),
        host_config: Some(HostConfig {
            port_bindings: Some(HashMap::from([(
                format!("{container_port}/tcp"),
                Some(vec![PortBinding {
                    host_ip: Some("127.0.0.1".to_owned()),
                    host_port: Some(host_port.map(|port| port.to_string()).unwrap_or_default()),
                }]),
            )])),
            ..Default::default()
        }),
        ..Default::default()
    };
    let options = CreateContainerOptionsBuilder::default().name(&name).build();
    let created = match docker
        .create_container(Some(options.clone()), body.clone())
        .await
    {
        Err(error) if status(&error) == Some(404) => {
            pull_image(&docker, image, tag).await;
            docker.create_container(Some(options), body).await
        }
        other => other,
    }
    .map_err(|error| error.to_string())?;
    if let Err(error) = docker.start_container(&created.id, None).await {
        remove_by_id(&docker, &created.id).await;
        return Err(error.to_string());
    }
    let inspect = docker
        .inspect_container(&created.id, None)
        .await
        .map_err(|error| error.to_string())?;
    let port = inspect
        .network_settings
        .and_then(|settings| settings.ports)
        .and_then(|ports| {
            ports
                .get(&format!("{container_port}/tcp"))
                .cloned()
                .flatten()
        })
        .and_then(|bindings| {
            bindings
                .iter()
                .find_map(|binding| binding.host_port.as_deref()?.parse::<u16>().ok())
        })
        .ok_or_else(|| "the dedicated container's port is not published".to_owned())?;
    Ok((created.id, port))
}

/// Last 50 log lines of a container, for failure messages.
pub(crate) async fn log_tail(docker: &Docker, id: &str) -> String {
    let options = LogsOptionsBuilder::default()
        .stdout(true)
        .stderr(true)
        .tail("50")
        .build();
    let mut lines = String::new();
    let mut logs = docker.logs(id, Some(options));
    while let Some(Ok(line)) = logs.next().await {
        lines.push_str(&line.to_string());
    }
    lines
}

/// Removes every container that carries the Forge test label: shared service containers and
/// dedicated ones a crashed test left behind. Returns how many were removed.
///
/// This is the explicit cleanup; tests never call it. Running tests that use a removed container
/// fail, so run it between test runs.
///
/// # Panics
///
/// Panics when Docker is unreachable or a removal fails.
pub async fn remove_test_containers() -> usize {
    remove_labelled(&[]).await
}

/// Removes the Forge-labelled containers that also match every Docker label filter in `also`
/// (the contract test narrows to its own containers this way, so it never removes shared ones).
async fn remove_labelled(also: &[&str]) -> usize {
    let docker = docker().await;
    let mut labels = vec![MANAGED_LABEL];
    labels.extend_from_slice(also);
    let filters = HashMap::from([("label", labels)]);
    let options = ListContainersOptionsBuilder::default()
        .all(true)
        .filters(&filters)
        .build();
    let containers = docker
        .list_containers(Some(options))
        .await
        .unwrap_or_else(|error| panic!("failed to list test containers: {error}"));
    let mut removed = 0;
    for container in containers {
        // Defence in depth: the daemon applied the label filter, check it again.
        let labelled = container
            .labels
            .as_ref()
            .is_some_and(|labels| labels.contains_key(MANAGED_LABEL));
        if let (true, Some(id)) = (labelled, container.id) {
            remove_by_id(&docker, &id).await;
            removed += 1;
        }
    }
    removed
}

fn status(error: &DockerError) -> Option<u16> {
    match error {
        DockerError::DockerResponseServerError { status_code, .. } => Some(*status_code),
        _ => None,
    }
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// FNV-1a, 64 bit: a fingerprint that is stable across Rust releases and processes, unlike
/// `DefaultHasher`.
pub(crate) struct Fnv64(u64);

impl Fnv64 {
    pub(crate) const fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    pub(crate) fn write(&mut self, part: &str) {
        for byte in part.bytes().chain([0xff]) {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }

    pub(crate) const fn finish(&self) -> u64 {
        self.0
    }
}

/// Real-Docker contract tests. Each test uses its own service fingerprint (a unique Redis
/// `--dbfilename`), so it never touches the shared service containers other tests use, and
/// removes what it created.
#[cfg(test)]
mod tests {
    use std::process::Stdio;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    const CHILD_ENV: &str = "ASTER_FORGE_TEST_CHILD_ENSURE";

    fn spec(seed: &str) -> ServiceSpec {
        ServiceSpec {
            service: "redistest",
            image: "redis",
            tag: "7-alpine",
            cmd: [
                "redis-server",
                "--save",
                "",
                "--appendonly",
                "no",
                "--dbfilename",
                &format!("forge-{seed}.rdb"),
            ]
            .map(str::to_owned)
            .to_vec(),
            env: Vec::new(),
            ports: vec![6379],
            shm_size: None,
            probe: ping,
        }
    }

    fn ping(endpoint: ServiceEndpoint) -> ProbeFuture {
        Box::pin(async move {
            let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", endpoint.port(6379)))
                .await
                .map_err(|error| error.to_string())?;
            stream
                .write_all(b"PING\r\n")
                .await
                .map_err(|error| error.to_string())?;
            let mut reply = [0_u8; 7];
            stream
                .read_exact(&mut reply)
                .await
                .map_err(|error| error.to_string())?;
            if &reply == b"+PONG\r\n" {
                Ok(())
            } else {
                Err(String::from_utf8_lossy(&reply).into_owned())
            }
        })
    }

    /// Patience that treats every container as past its startup grace.
    fn impatient(unresponsive: Duration) -> Patience {
        Patience {
            startup_grace: Duration::ZERO,
            unresponsive,
        }
    }

    /// Sends one inline command on a raw connection and reads the first reply line.
    async fn command(stream: &mut tokio::net::TcpStream, line: &str) -> String {
        stream
            .write_all(format!("{line}\r\n").as_bytes())
            .await
            .expect("send");
        let mut reply = Vec::new();
        let mut byte = [0_u8; 1];
        while !reply.ends_with(b"\r\n") {
            stream.read_exact(&mut byte).await.expect("reply");
            reply.push(byte[0]);
        }
        String::from_utf8_lossy(&reply).trim_end().to_owned()
    }

    fn seed() -> String {
        uuid::Uuid::new_v4().simple().to_string()[..12].to_owned()
    }

    async fn inspect_id(name: &str) -> Option<String> {
        docker()
            .await
            .inspect_container(name, None)
            .await
            .ok()
            .and_then(|inspect| inspect.id)
    }

    async fn exists(id: &str) -> bool {
        docker().await.inspect_container(id, None).await.is_ok()
    }

    async fn cleanup(spec: &ServiceSpec) {
        if let Some(id) = inspect_id(&spec.container_name()).await {
            remove_by_id(&docker().await, &id).await;
        }
    }

    /// Creates a container under the spec's name the way another (or a broken) process would.
    async fn plant(
        spec: &ServiceSpec,
        labels: HashMap<String, String>,
        publish: bool,
        cmd: Option<Vec<String>>,
        start: bool,
    ) -> String {
        let docker = docker().await;
        let mut body = create_body(spec, &spec.fingerprint());
        body.labels = Some(labels);
        if !publish {
            body.host_config = Some(HostConfig::default());
        }
        if cmd.is_some() {
            body.cmd = cmd;
        }
        let options = CreateContainerOptionsBuilder::default()
            .name(&spec.container_name())
            .build();
        let id = if let Ok(response) = docker
            .create_container(Some(options.clone()), body.clone())
            .await
        {
            response.id
        } else {
            pull(&docker, spec).await;
            docker
                .create_container(Some(options), body)
                .await
                .expect("plant container")
                .id
        };
        if start {
            docker
                .start_container(&id, None)
                .await
                .expect("start planted");
        }
        id
    }

    fn forge_labels(
        spec: &ServiceSpec,
        fingerprint: &str,
        created: u64,
    ) -> HashMap<String, String> {
        HashMap::from([
            (MANAGED_LABEL.to_owned(), "true".to_owned()),
            (SERVICE_LABEL.to_owned(), spec.service.to_owned()),
            (FINGERPRINT_LABEL.to_owned(), fingerprint.to_owned()),
            (CREATED_LABEL.to_owned(), created.to_string()),
        ])
    }

    #[test]
    fn fingerprint_is_stable_and_covers_the_configuration() {
        let base = spec("same");
        assert_eq!(base.fingerprint(), spec("same").fingerprint());
        assert_eq!(base.container_name(), spec("same").container_name());
        assert!(
            base.container_name()
                .starts_with("aster-forge-test-redistest-")
        );
        let mut changed = spec("same");
        changed.tag = "7.4-alpine";
        assert_ne!(base.fingerprint(), changed.fingerprint());
        let mut changed = spec("same");
        changed.env.push("A=1".to_owned());
        assert_ne!(base.fingerprint(), changed.fingerprint());
        let mut changed = spec("same");
        changed.shm_size = Some(1);
        assert_ne!(base.fingerprint(), changed.fingerprint());
        assert_ne!(base.fingerprint(), spec("other").fingerprint());
        // A known value: the fingerprint must not change across Rust releases or processes.
        let mut hash = Fnv64::new();
        hash.write("a");
        assert_eq!(hash.finish(), 0x089b_c907_b544_c769);
    }

    #[tokio::test]
    async fn a_healthy_container_is_reused() {
        let spec = spec(&seed());
        let first = ensure_service(&spec).await;
        let second = ensure_service(&spec).await;
        assert_eq!(first, second);
        cleanup(&spec).await;
    }

    /// Every broken state is replaced by a fresh, healthy container, and the broken one is gone.
    #[tokio::test]
    async fn broken_containers_are_recreated() {
        // Stopped.
        let stopped = spec(&seed());
        let original = ensure_service(&stopped).await;
        docker()
            .await
            .stop_container(&original.container_id, None)
            .await
            .expect("stop");
        let replaced = ensure_service(&stopped).await;
        assert_ne!(replaced.container_id, original.container_id);
        assert!(!exists(&original.container_id).await);
        cleanup(&stopped).await;

        // Removed.
        let removed = spec(&seed());
        let original = ensure_service(&removed).await;
        remove_by_id(&docker().await, &original.container_id).await;
        let replaced = ensure_service(&removed).await;
        assert_ne!(replaced.container_id, original.container_id);
        cleanup(&removed).await;

        // Wrong configuration: Forge labels, another fingerprint.
        let wrong_config = spec(&seed());
        let planted = plant(
            &wrong_config,
            forge_labels(&wrong_config, "000000000000", unix_now()),
            true,
            None,
            true,
        )
        .await;
        let replaced = ensure_service(&wrong_config).await;
        assert_ne!(replaced.container_id, planted);
        assert!(!exists(&planted).await);
        cleanup(&wrong_config).await;

        // Running, but its port is not published.
        let no_port = spec(&seed());
        let planted = plant(
            &no_port,
            forge_labels(&no_port, &no_port.fingerprint(), unix_now()),
            false,
            None,
            true,
        )
        .await;
        let replaced = ensure_service_with(&no_port, impatient(Duration::from_secs(5))).await;
        assert_ne!(replaced.container_id, planted);
        assert!(!exists(&planted).await);
        cleanup(&no_port).await;
    }

    /// A running container that never answers its probe is not removed, however old: the ensure
    /// waits, then panics with a diagnosis, and the container is still there.
    #[tokio::test]
    async fn a_running_container_that_does_not_answer_is_never_removed() {
        let spec = spec(&seed());
        let planted = plant(
            &spec,
            forge_labels(&spec, &spec.fingerprint(), unix_now() - 3_600),
            true,
            Some(vec!["sleep".to_owned(), "3600".to_owned()]),
            true,
        )
        .await;
        let attempt = tokio::spawn({
            let spec = spec.clone();
            async move { ensure_service_with(&spec, impatient(Duration::from_secs(3))).await }
        })
        .await;
        let panic = attempt.expect_err("must give up").into_panic();
        let message = panic.downcast_ref::<String>().cloned().unwrap_or_default();
        assert!(message.contains("It is not removed"), "{message}");
        assert!(exists(&planted).await, "the container is kept");
        cleanup(&spec).await;
    }

    /// A paused container (unreachable for a while) is waited for and kept, not replaced.
    #[tokio::test]
    async fn a_temporarily_paused_container_is_waited_for_and_kept() {
        let spec = spec(&seed());
        let original = ensure_service(&spec).await;
        docker()
            .await
            .pause_container(&original.container_id)
            .await
            .expect("pause");
        let resume = {
            let id = original.container_id.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(2)).await;
                docker().await.unpause_container(&id).await
            })
        };
        let endpoint = ensure_service_with(&spec, impatient(Duration::from_mins(1))).await;
        resume.await.expect("resume task").expect("unpause");
        assert_eq!(endpoint, original);
        cleanup(&spec).await;
    }

    /// A container at its connection limit refuses the probe; it is waited for and kept.
    #[tokio::test]
    async fn a_container_at_its_connection_limit_is_waited_for_and_kept() {
        let spec = spec(&seed());
        let original = ensure_service(&spec).await;
        let mut only_client = tokio::net::TcpStream::connect(("127.0.0.1", original.port(6379)))
            .await
            .expect("connect");
        assert_eq!(
            command(&mut only_client, "CONFIG SET maxclients 1").await,
            "+OK"
        );
        let released = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            drop(only_client);
        });
        let endpoint = ensure_service_with(&spec, impatient(Duration::from_mins(1))).await;
        released.await.expect("release task");
        assert_eq!(endpoint, original);
        cleanup(&spec).await;
    }

    /// The per-process handle follows the container: replaced by another process, it is rebuilt
    /// (with its one-time initialization) for the new container and port.
    #[tokio::test]
    async fn the_service_cache_follows_a_replaced_container() {
        static CACHE: ServiceCache<(String, u16)> = ServiceCache::new();
        static INITS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let spec = spec(&seed());
        let handle = |endpoint: ServiceEndpoint| async move {
            INITS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            (endpoint.container_id.clone(), endpoint.port(6379))
        };
        let first = CACHE.get(&spec, handle).await;
        assert_eq!(
            CACHE.get(&spec, handle).await,
            first,
            "unchanged container, cached"
        );
        assert_eq!(INITS.load(std::sync::atomic::Ordering::SeqCst), 1);
        remove_by_id(&docker().await, &first.0).await;
        let second = CACHE.get(&spec, handle).await;
        assert_ne!(second.0, first.0, "a new container");
        assert_eq!(INITS.load(std::sync::atomic::Ordering::SeqCst), 2);
        cleanup(&spec).await;
    }

    /// A container another process created but has not started yet is waited for, not removed.
    #[tokio::test]
    async fn a_young_container_that_is_still_starting_is_awaited() {
        let spec = spec(&seed());
        let planted = plant(
            &spec,
            forge_labels(&spec, &spec.fingerprint(), unix_now()),
            true,
            None,
            false,
        )
        .await;
        let starter = {
            let planted = planted.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                docker().await.start_container(&planted, None).await
            })
        };
        let endpoint = ensure_service(&spec).await;
        starter.await.expect("starter task").expect("start");
        assert_eq!(endpoint.container_id, planted);
        cleanup(&spec).await;
    }

    /// The same container past the grace period is broken and replaced.
    #[tokio::test]
    async fn an_old_container_that_never_started_is_replaced() {
        let spec = spec(&seed());
        let planted = plant(
            &spec,
            forge_labels(&spec, &spec.fingerprint(), unix_now() - 3_600),
            true,
            None,
            false,
        )
        .await;
        let endpoint = ensure_service(&spec).await;
        assert_ne!(endpoint.container_id, planted);
        assert!(!exists(&planted).await);
        cleanup(&spec).await;
    }

    /// A container under the name without the Forge label is never touched.
    #[tokio::test]
    async fn a_container_without_forge_labels_is_never_touched() {
        let spec = spec(&seed());
        let planted = plant(&spec, HashMap::new(), true, None, true).await;
        let attempt = tokio::spawn({
            let spec = spec.clone();
            async move { ensure_service(&spec).await }
        })
        .await;
        assert!(attempt.expect_err("must refuse").is_panic());
        assert!(
            exists(&planted).await,
            "the foreign container is still there"
        );
        remove_by_id(&docker().await, &planted).await;
    }

    /// Explicit cleanup removes Forge-labelled containers only.
    #[tokio::test]
    async fn explicit_cleanup_removes_only_forge_containers() {
        let seed = seed();
        let labelled = spec(&format!("{seed}a"));
        let mut labels = forge_labels(&labelled, &labelled.fingerprint(), unix_now());
        labels.insert(
            "io.astercommunity.forge-test.cleanup-test".to_owned(),
            seed.clone(),
        );
        let forge = plant(&labelled, labels, false, None, false).await;
        let foreign_spec = spec(&format!("{seed}b"));
        let foreign = plant(
            &foreign_spec,
            HashMap::from([(
                "io.astercommunity.forge-test.cleanup-test".to_owned(),
                seed.clone(),
            )]),
            false,
            None,
            false,
        )
        .await;
        let removed =
            remove_labelled(&[&format!("io.astercommunity.forge-test.cleanup-test={seed}")]).await;
        assert_eq!(removed, 1);
        assert!(!exists(&forge).await);
        assert!(exists(&foreign).await);
        remove_by_id(&docker().await, &foreign).await;
    }

    /// Several processes ensuring the same service at once end with exactly one container.
    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_processes_converge_on_one_container() {
        if let Ok(seed) = std::env::var(CHILD_ENV) {
            let endpoint = ensure_service(&spec(&seed)).await;
            println!("FORGE_CONTAINER_ID={}", endpoint.container_id);
            return;
        }
        let seed = seed();
        let exe = std::env::current_exe().expect("test binary");
        let children: Vec<_> = (0..4)
            .map(|_| {
                tokio::process::Command::new(&exe)
                    .args([
                        "docker::tests::concurrent_processes_converge_on_one_container",
                        "--exact",
                        "--nocapture",
                        "--test-threads",
                        "1",
                    ])
                    .env(CHILD_ENV, &seed)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .expect("spawn child test process")
            })
            .collect();
        let mut ids = Vec::new();
        for child in children {
            let output = child.wait_with_output().await.expect("child output");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success(),
                "child failed: {stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            // libtest prints the test name on the same line before the test's own output.
            let id = stdout
                .lines()
                .find_map(|line| line.split("FORGE_CONTAINER_ID=").nth(1))
                .map(str::trim)
                .expect("child printed its container id")
                .to_owned();
            ids.push(id);
        }
        ids.dedup();
        assert_eq!(
            ids.len(),
            1,
            "every process uses the same container: {ids:?}"
        );
        let name = spec(&seed).container_name();
        let filters = HashMap::from([("name", vec![name.as_str()])]);
        let options = ListContainersOptionsBuilder::default()
            .all(true)
            .filters(&filters)
            .build();
        let listed = docker()
            .await
            .list_containers(Some(options))
            .await
            .expect("list");
        assert_eq!(listed.len(), 1);
        cleanup(&spec(&seed)).await;
    }
}
