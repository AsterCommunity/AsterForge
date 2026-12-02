//! Shared, ownerless service containers, and dedicated containers owned by one test.
//!
//! # Shared service containers
//!
//! A service container is keyed by its service name plus a fingerprint of its whole
//! configuration (image, tag, command, environment, ports, shared memory, and the
//! [`CONTAINER_FORMAT`] of these rules). The key is the container name, so a machine runs one
//! container per service configuration, whatever the checkout, product, Forge version or test
//! process using it.
//!
//! **Arbitration.** Every mutation of a shared container (create, start, replace) happens while
//! holding a host-wide advisory file lock for its name, in a fixed directory (`/tmp` on Unix,
//! `%ProgramData%` on Windows; never `TMPDIR`, which differs between processes). The
//! operating system releases the lock when the holder exits, however it exits. Under the lock the
//! container is inspected again and acted on from that fresh state. Reusing a healthy, running
//! container is lock-free: it changes nothing.
//!
//! **Invariants.**
//!
//! 1. A creator holds the lock from `create` until the container answers its probe. Any other
//!    process that finds the container not usable waits for the lock first, so it never judges a
//!    container that is still being created.
//! 2. A shared container is replaced only in a deterministic state, observed under the lock:
//!    missing, its labels do not match (another configuration or format under the name), not
//!    running (exited, dead, or created and never started: its creator died, since a live creator
//!    would hold the lock), or running without its port published. It is removed by id, then
//!    recreated. One seen not running is removed only while it still is not (never forced): a
//!    container started since it was observed is kept and observed again.
//! 3. A running container that does not answer its probe, or a paused or restarting one, is never
//!    removed: another process may be using it, and the cause is usually transient (a connection
//!    limit, crash recovery, an overloaded host). The ensure waits (two minutes by default),
//!    then panics with a diagnosis and the log tail.
//! 4. A per-process handle is returned only for the container it was built for, re-verified as
//!    running (not paused) on every use.
//! 5. Only containers with the Forge label are touched. A container under the name without it
//!    makes the ensure panic. Nothing removes a shared container except rule 2 and
//!    [`remove_test_containers`].
//!
//! **Failure model.**
//!
//! - A creator crashes or is killed (including `kill -9`) mid-create: the lock is released by the
//!   operating system; the next ensure finds a created-but-not-started container (rule 2), or a
//!   running one still booting, which it waits for (rule 3).
//! - A container is paused, or overloaded: waited for, never removed (rule 3).
//! - Concurrent processes, also from other products or Forge versions: they share the lock for a
//!   name; different configurations or [`CONTAINER_FORMAT`] versions have different names, so
//!   they never judge each other's containers.
//!
//! Only local Docker daemons are supported (the Unix socket, Docker Desktop, `OrbStack`, Colima,
//! or the Windows named pipe): published ports are reached on `127.0.0.1`, and every client of the
//! daemon is assumed to run on this host (the lock is a host lock).
//!
//! # Dedicated containers
//!
//! A dedicated container belongs to one test. Its guard exists before the container does: it
//! owns a unique name (with the process id) from before the create request, binds to the id once
//! known, and removes the container by id on drop (a cancelled or failed start included).
//! Containers left by a crashed process (its process id no longer alive), or older than
//! [`DEDICATED_MAX_AGE`], are reclaimed whenever a dedicated container is started.

use std::collections::HashMap;
use std::fs::File;
use std::future::Future;
use std::path::PathBuf;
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
/// Label carrying the process id of a dedicated container's owner.
pub const OWNER_PID_LABEL: &str = "io.astercommunity.forge-test.owner-pid";
/// Label marking a dedicated (unshared) container.
pub const DEDICATED_LABEL: &str = "io.astercommunity.forge-test.dedicated";

/// Version of the container contract: naming, labels, the arbitration lock, which states replace
/// a container, and what the probes check. It is part of every fingerprint, so Forge versions
/// with different rules use different containers and never judge (or remove) each other's.
pub const CONTAINER_FORMAT: &str = "forge-test-container/3";
/// The patience of a normal ensure.
const DEFAULT_PATIENCE: Patience = Patience {
    unresponsive: Duration::from_mins(2),
};
/// Readiness budget for a container this process created.
const READINESS_TIMEOUT: Duration = Duration::from_mins(3);
/// Bounded retries when starting a freshly created container fails (`OrbStack` can keep a stale
/// network endpoint for a removed name for a while).
const START_ATTEMPTS: u32 = 5;
/// Upper bound on one ensure, the wait for the lock included.
const ENSURE_TIMEOUT: Duration = Duration::from_mins(5);
/// Upper bound on one backend probe.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Dedicated containers older than this are reclaimed whatever their owner.
pub const DEDICATED_MAX_AGE: Duration = Duration::from_hours(6);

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

/// How long an ensure waits on a container that runs but does not answer.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Patience {
    /// How long a running container whose probe fails (or a paused one) is waited for before the
    /// ensure panics.
    pub(crate) unresponsive: Duration,
}

/// What an inspection found.
#[derive(Debug, PartialEq, Eq)]
enum Observed {
    /// No container under the name.
    Missing,
    /// Running, configured as expected, answering.
    Usable(ServiceEndpoint),
    /// A deterministic state no waiting fixes: replace it (under the lock).
    Replace { id: String, reason: ReplaceReason },
    /// Running but not answering, paused or restarting: wait, never remove.
    Unresponsive { id: String, problem: String },
}

/// Why a container is replaced.
#[derive(Debug, PartialEq, Eq)]
enum ReplaceReason {
    /// Its labels do not carry this configuration's service and fingerprint.
    ConfigurationMismatch,
    /// Exited, dead, being removed, or without a state.
    NotRunning(Option<ContainerStateStatusEnum>),
    /// Created and never started; seen under the lock, so its creator died.
    NeverStarted,
    /// Running without its port published.
    PortNotPublished,
}

impl ReplaceReason {
    /// How the container is removed. One seen stopped is removed only if it is still stopped
    /// (something may have started it since); one that runs is unusable to everyone (another
    /// configuration, no port), so it is removed running.
    const fn removal(&self) -> RemoveMode {
        match self {
            Self::NotRunning(_) | Self::NeverStarted => RemoveMode::IfStopped,
            Self::ConfigurationMismatch | Self::PortNotPublished => RemoveMode::Force,
        }
    }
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

/// The host-wide advisory lock arbitrating one shared container name. Held while the file is
/// open; the operating system releases it when the process exits.
struct HostLock {
    _file: File,
}

impl HostLock {
    /// The lock directory is fixed per host, never derived from the process environment
    /// (`TMPDIR` differs between shells and users), so every process using the daemon finds the
    /// same lock for a name.
    fn directory() -> PathBuf {
        #[cfg(unix)]
        {
            PathBuf::from("/tmp/aster-forge-test-locks")
        }
        #[cfg(not(unix))]
        {
            std::env::var_os("ProgramData")
                .map_or_else(std::env::temp_dir, PathBuf::from)
                .join("aster-forge-test-locks")
        }
    }

    fn path(name: &str) -> PathBuf {
        Self::directory().join(format!("{name}.lock"))
    }

    /// Takes the lock, polling so that the wait stays cancellable and bounded by the ensure.
    async fn acquire(name: &str) -> Self {
        let path = Self::path(name);
        let directory = Self::directory();
        std::fs::create_dir_all(&directory)
            .unwrap_or_else(|error| panic!("cannot create {}: {error}", directory.display()));
        // Shared by every user of the daemon on this host: the directory is sticky and
        // world-writable, and a lock file another user created is locked through a read-only
        // handle (advisory locks do not need write access).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o1777));
        }
        let file = Self::open(&path)
            .unwrap_or_else(|error| panic!("cannot open {}: {error}", path.display()));
        let mut contended = false;
        loop {
            match file.try_lock() {
                Ok(()) => return Self { _file: file },
                Err(std::fs::TryLockError::WouldBlock) => {
                    if !contended {
                        contended = true;
                        crate::pause::point(&format!("docker.lock_busy:{name}")).await;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(std::fs::TryLockError::Error(error)) => {
                    panic!("cannot lock {}: {error}", path.display())
                }
            }
        }
    }

    /// Opens (creating it, readable and writable by everyone) the lock file; a file another user
    /// created and this one cannot write is opened read-only, which is enough to lock it.
    fn open(path: &std::path::Path) -> std::io::Result<File> {
        let mut options = File::options();
        options.create(true).truncate(false).write(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o666);
        match options.open(path) {
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                File::options().read(true).open(path)
            }
            other => other,
        }
    }
}

/// Ensures the shared container for `spec` exists and is usable, and returns its endpoint.
///
/// Concurrent callers (threads or processes) converge on one container (see the module docs for
/// the rules and the failure model).
///
/// # Panics
///
/// Panics when Docker is unreachable, a container with the name exists without the Forge label, a
/// freshly created container stays unhealthy, a running container does not answer its probe for
/// two minutes (with a diagnosis and its log tail), or the ensure takes longer than five minutes.
pub async fn ensure_service(spec: &ServiceSpec) -> ServiceEndpoint {
    ensure_service_with(spec, DEFAULT_PATIENCE).await
}

pub(crate) async fn ensure_service_with(spec: &ServiceSpec, patience: Patience) -> ServiceEndpoint {
    let deadline = tokio::time::Instant::now() + ENSURE_TIMEOUT;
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
    // Since when the same container has been unresponsive.
    let mut unresponsive: Option<(String, tokio::time::Instant)> = None;
    loop {
        // Lock-free reuse: a usable container changes nothing.
        match observe(&docker, spec).await {
            Observed::Usable(endpoint) => return endpoint,
            Observed::Missing => crate::pause::point(&format!("docker.missing:{name}")).await,
            _ => {}
        }
        let lock = HostLock::acquire(&name).await;
        match observe(&docker, spec).await {
            Observed::Usable(endpoint) => return endpoint,
            Observed::Missing => {
                if let Some(endpoint) = create_and_start(&docker, spec, deadline).await {
                    return endpoint;
                }
                note(format!("the name {name} was taken while creating it"));
            }
            Observed::Replace { id, reason } => {
                tracing::warn!(container = %name, %reason, "replacing a shared test container");
                crate::pause::point(&format!("docker.replacing:{name}")).await;
                match remove_by_id(&docker, &id, reason.removal()).await {
                    Removal::Removed | Removal::Gone => {
                        note(format!("{id} was replaced: {reason}"));
                        if let Some(endpoint) = create_and_start(&docker, spec, deadline).await {
                            return endpoint;
                        }
                        note(format!("the name {name} was taken while recreating it"));
                    }
                    // Started since it was seen stopped, or still there: look again.
                    Removal::Running | Removal::Remains => {
                        note(format!("{id} changed while being replaced ({reason})"));
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
            Observed::Unresponsive { id, problem } => {
                // Nothing to change: release the lock and wait, bounded.
                drop(lock);
                note(format!("{id} does not answer: {problem}"));
                crate::pause::point(&format!("docker.unresponsive:{name}")).await;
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
                    "shared test container {name} ({id}) is running but has not answered its \
                     probe for {:?}: {problem}. It is not removed: other test processes may be \
                     using it, and the cause is usually transient (a connection limit, crash \
                     recovery, a paused container, an overloaded host). If it is really broken, \
                     remove it between test runs with `aster_forge_test::remove_test_containers()`. \
                     Log tail:\n{}",
                    patience.unresponsive,
                    log_tail(&docker, &id).await
                );
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

/// Inspects the container under the spec's name and classifies it.
async fn observe(docker: &Docker, spec: &ServiceSpec) -> Observed {
    let name = spec.container_name();
    match docker.inspect_container(&name, None).await {
        Ok(inspect) => classify(spec, &inspect).await,
        Err(error) if status(&error) == Some(404) => Observed::Missing,
        Err(error) => panic!("failed to inspect test container {name}: {error}"),
    }
}

async fn classify(spec: &ServiceSpec, inspect: &ContainerInspectResponse) -> Observed {
    let name = spec.container_name();
    let id = inspect.id.clone().unwrap_or_default();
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
    let status = inspect.state.as_ref().and_then(|state| state.status);
    // Paused or restarting containers are protected whatever their labels say.
    if let Some(ContainerStateStatusEnum::PAUSED | ContainerStateStatusEnum::RESTARTING) = status {
        return Observed::Unresponsive {
            id,
            problem: format!("the container is {status:?}"),
        };
    }
    let replace = |reason| Observed::Replace {
        id: id.clone(),
        reason,
    };
    if labels.get(FINGERPRINT_LABEL).map(String::as_str) != Some(spec.fingerprint().as_str())
        || labels.get(SERVICE_LABEL).map(String::as_str) != Some(spec.service)
    {
        return replace(ReplaceReason::ConfigurationMismatch);
    }
    match status {
        Some(ContainerStateStatusEnum::RUNNING) => {}
        Some(ContainerStateStatusEnum::CREATED) => return replace(ReplaceReason::NeverStarted),
        _ => return replace(ReplaceReason::NotRunning(status)),
    }
    let Some(endpoint) = published_endpoint(spec, inspect) else {
        return replace(ReplaceReason::PortNotPublished);
    };
    match probe(spec, endpoint.clone()).await {
        Ok(()) => Observed::Usable(endpoint),
        Err(problem) => Observed::Unresponsive { id, problem },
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

/// With the lock held: creates and starts the container, and waits until it answers. `None` when
/// the name is taken (by a removal still in progress, or by anything else): the caller observes
/// the name again rather than acting on what it saw before.
async fn create_and_start(
    docker: &Docker,
    spec: &ServiceSpec,
    deadline: tokio::time::Instant,
) -> Option<ServiceEndpoint> {
    let name = spec.container_name();
    for attempt in 1..=START_ATTEMPTS {
        let id = create(docker, spec, &name).await?;
        crate::pause::point(&format!("docker.created:{name}")).await;
        match docker.start_container(&id, None).await {
            Ok(()) => return Some(wait_until_healthy(docker, spec, &id, deadline).await),
            Err(error) => {
                // The error may hide a start that took effect (a lost response): a running
                // container may already serve lock-free readers, so only a stopped one goes.
                match remove_by_id(docker, &id, RemoveMode::IfStopped).await {
                    Removal::Running => {
                        return Some(wait_until_healthy(docker, spec, &id, deadline).await);
                    }
                    Removal::Remains => return None,
                    Removal::Removed | Removal::Gone => {}
                }
                tracing::warn!(
                    container = %name,
                    attempt,
                    %error,
                    "starting a new shared test container failed; retrying"
                );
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

/// With the lock held: creates the container; `None` when the name is taken.
async fn create(docker: &Docker, spec: &ServiceSpec, name: &str) -> Option<String> {
    let options = CreateContainerOptionsBuilder::default().name(name).build();
    let mut pulled = false;
    loop {
        match docker
            .create_container(
                Some(options.clone()),
                create_body(spec, &spec.fingerprint()),
            )
            .await
        {
            Ok(response) => return Some(response.id),
            Err(error) if status(&error) == Some(409) => {
                tokio::time::sleep(Duration::from_millis(200)).await;
                return None;
            }
            Err(error) if status(&error) == Some(404) && !pulled => {
                pull_image(docker, spec.image, spec.tag).await;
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
            && inspect.state.as_ref().and_then(|state| state.status)
                == Some(ContainerStateStatusEnum::RUNNING)
            && let Some(endpoint) = published_endpoint(spec, &inspect)
            && probe(spec, endpoint.clone()).await.is_ok()
        {
            return endpoint;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!(
        "freshly created test container {} did not become healthy in time; log tail:\n{}",
        spec.container_name(),
        log_tail(docker, id).await
    )
}

/// Per-process cache of a service handle, bound to the container it was built for.
///
/// A lookup inspects the container by name: while it is the same container and its status is
/// `running` (a paused container is not), the cached handle is returned without probing the
/// backend again. Otherwise the container is ensured (waiting for a paused one, replacing a
/// broken one) and the handle rebuilt for the container found, including its one-time
/// initialization.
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

/// Whether the container named `name` is still the container `id`, with status `running`.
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
                && inspect.state.and_then(|state| state.status)
                    == Some(ContainerStateStatusEnum::RUNNING)
        })
}

/// How a container is removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RemoveMode {
    /// Killed first if it runs: for containers nobody can be using.
    Force,
    /// Only while it is not running (the daemon refuses otherwise): for a container seen stopped,
    /// which may have been started since.
    IfStopped,
}

/// What a removal did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Removal {
    /// This call removed the container.
    Removed,
    /// It was already gone, or another removal was in progress.
    Gone,
    /// [`RemoveMode::IfStopped`] found it running (or paused, or restarting) and left it.
    Running,
    /// The daemon refused, and it is still there, not running and not being removed: observe it
    /// again.
    Remains,
}

/// Removes a container by id.
pub(crate) async fn remove_by_id(docker: &Docker, id: &str, mode: RemoveMode) -> Removal {
    let options = RemoveContainerOptionsBuilder::default()
        .force(mode == RemoveMode::Force)
        .v(true)
        .build();
    match docker.remove_container(id, Some(options)).await {
        Ok(()) => Removal::Removed,
        Err(error) if status(&error) == Some(404) => Removal::Gone,
        // A conflict is a removal in progress, or (not forced) a container that runs: tell them
        // apart from its state rather than from the message.
        Err(error) if status(&error) == Some(409) => match docker.inspect_container(id, None).await
        {
            Ok(inspect)
                if matches!(
                    inspect.state.as_ref().and_then(|state| state.status),
                    Some(
                        ContainerStateStatusEnum::RUNNING
                            | ContainerStateStatusEnum::PAUSED
                            | ContainerStateStatusEnum::RESTARTING
                    )
                ) =>
            {
                Removal::Running
            }
            Ok(inspect)
                if inspect.state.as_ref().and_then(|state| state.status)
                    == Some(ContainerStateStatusEnum::REMOVING) =>
            {
                Removal::Gone
            }
            Ok(_) => Removal::Remains,
            Err(inspect) if status(&inspect) == Some(404) => Removal::Gone,
            Err(inspect) => panic!("failed to inspect test container {id} ({error}): {inspect}"),
        },
        Err(error) => panic!("failed to remove test container {id}: {error}"),
    }
}

/// A container owned by one test: unshared, published only on `127.0.0.1`, removed when dropped.
///
/// The guard exists before the container: it owns a unique name (with this process's id) from
/// before the create request, so a cancelled or failed start still removes whatever was created.
#[cfg(feature = "redis-core")]
pub(crate) struct DedicatedContainer {
    name: String,
    id: Option<String>,
    port: u16,
}

#[cfg(feature = "redis-core")]
impl DedicatedContainer {
    /// Creates and starts a dedicated container publishing `container_port` on
    /// `127.0.0.1:host_port` (an ephemeral port when `host_port` is `None`). Reclaims the dedicated
    /// containers of dead processes first.
    ///
    /// # Errors
    ///
    /// Returns the Docker error when the container cannot be created, started or inspected; the
    /// guard has removed it by then.
    pub(crate) async fn start(
        image: &str,
        tag: &str,
        cmd: &[&str],
        container_port: u16,
        host_port: Option<u16>,
    ) -> Result<Self, String> {
        let docker = docker().await;
        reclaim_dedicated(&docker, DEDICATED_MAX_AGE).await;
        let mut guard = Self {
            name: format!(
                "aster-forge-test-dedicated-{}-{}",
                std::process::id(),
                &uuid::Uuid::new_v4().simple().to_string()[..12]
            ),
            id: None,
            port: 0,
        };
        let body = ContainerCreateBody {
            image: Some(format!("{image}:{tag}")),
            cmd: (!cmd.is_empty()).then(|| cmd.iter().map(|part| (*part).to_owned()).collect()),
            labels: Some(HashMap::from([
                (MANAGED_LABEL.to_owned(), "true".to_owned()),
                (DEDICATED_LABEL.to_owned(), "true".to_owned()),
                (OWNER_PID_LABEL.to_owned(), std::process::id().to_string()),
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
        let options = CreateContainerOptionsBuilder::default()
            .name(&guard.name)
            .build();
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
        guard.id = Some(created.id.clone());
        docker
            .start_container(&created.id, None)
            .await
            .map_err(|error| error.to_string())?;
        guard.port = await_published_port(container_port, PORT_PUBLISH_TIMEOUT, || async {
            docker
                .inspect_container(&created.id, None)
                .await
                .map_err(|error| error.to_string())
        })
        .await?;
        Ok(guard)
    }

    /// Docker container id.
    pub(crate) fn id(&self) -> &str {
        self.id.as_deref().unwrap_or(&self.name)
    }

    /// Published host port.
    pub(crate) const fn port(&self) -> u16 {
        self.port
    }
}

#[cfg(feature = "redis-core")]
impl Drop for DedicatedContainer {
    fn drop(&mut self) {
        // By id once known; by the unique name otherwise (a create cancelled before the id came
        // back). Only a Forge-labelled dedicated container of this process is removed.
        let target = self.id.clone().unwrap_or_else(|| self.name.clone());
        crate::resource::blocking_cleanup(
            &format!("dedicated test container {target}"),
            Duration::from_secs(15),
            async move {
                let docker = docker().await;
                match docker.inspect_container(&target, None).await {
                    Ok(inspect) if is_own_dedicated(&inspect) => {
                        if let Some(id) = inspect.id {
                            remove_by_id(&docker, &id, RemoveMode::Force).await;
                        }
                        Ok(())
                    }
                    Ok(_) => Err(format!(
                        "{target} is not this process's dedicated container"
                    )),
                    Err(error) if status(&error) == Some(404) => Ok(()),
                    Err(error) => Err(error.to_string()),
                }
            },
        );
    }
}

/// How long a started dedicated container may take to report its published port.
#[cfg(feature = "redis-core")]
const PORT_PUBLISH_TIMEOUT: Duration = Duration::from_secs(10);

/// Inspects until `container_port` is published, for at most `timeout`.
///
/// The ephemeral host port can be reported after the start request has returned: on a heavily
/// overloaded host (an emulator and several parallel builds) the daemon published it late and a
/// single inspection found none. That was not reproducible on an idle host (39+ runs), so the
/// wait is bounded rather than assumed away.
#[cfg(feature = "redis-core")]
async fn await_published_port<F, Fut>(
    container_port: u16,
    timeout: Duration,
    mut inspect: F,
) -> Result<u16, String>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<ContainerInspectResponse, String>>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(port) = published_port(&inspect().await?, container_port) {
            return Ok(port);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "the dedicated container's port {container_port} is not published after \
                 {timeout:?}"
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(feature = "redis-core")]
fn published_port(inspect: &ContainerInspectResponse, container_port: u16) -> Option<u16> {
    inspect
        .network_settings
        .as_ref()?
        .ports
        .as_ref()?
        .get(&format!("{container_port}/tcp"))?
        .as_ref()?
        .iter()
        .find_map(|binding| binding.host_port.as_deref()?.parse::<u16>().ok())
}

#[cfg(feature = "redis-core")]
fn is_own_dedicated(inspect: &ContainerInspectResponse) -> bool {
    let labels = inspect
        .config
        .as_ref()
        .and_then(|config| config.labels.clone())
        .unwrap_or_default();
    labels.contains_key(MANAGED_LABEL)
        && labels.contains_key(DEDICATED_LABEL)
        && labels.get(OWNER_PID_LABEL).map(String::as_str)
            == Some(std::process::id().to_string().as_str())
}

/// Removes dedicated containers whose owning process is gone, or older than `max_age`. Returns
/// how many were removed.
#[cfg(feature = "redis-core")]
pub(crate) async fn reclaim_dedicated(docker: &Docker, max_age: Duration) -> usize {
    let filters = HashMap::from([("label", vec![MANAGED_LABEL, DEDICATED_LABEL])]);
    let options = ListContainersOptionsBuilder::default()
        .all(true)
        .filters(&filters)
        .build();
    let Ok(containers) = docker.list_containers(Some(options)).await else {
        return 0;
    };
    let now = unix_now();
    let mut removed = 0;
    for container in containers {
        let labels = container.labels.unwrap_or_default();
        let owner_gone = labels
            .get(OWNER_PID_LABEL)
            .and_then(|pid| pid.parse::<u32>().ok())
            .is_some_and(|pid| !process_alive(pid));
        let too_old = labels
            .get(CREATED_LABEL)
            .and_then(|created| created.parse::<u64>().ok())
            .is_some_and(|created| now.saturating_sub(created) > max_age.as_secs());
        if (owner_gone || too_old)
            && let Some(id) = container.id
            && remove_by_id(docker, &id, RemoveMode::Force).await == Removal::Removed
        {
            removed += 1;
        }
    }
    removed
}

/// Whether a process with this id runs on this host.
#[cfg(all(feature = "redis-core", unix))]
fn process_alive(pid: u32) -> bool {
    let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return false;
    };
    // Permission denied still means the process exists.
    !matches!(
        rustix::process::test_kill_process(pid),
        Err(rustix::io::Errno::SRCH)
    )
}

/// Without a portable liveness check, only the age reclaims dedicated containers.
#[cfg(all(feature = "redis-core", not(unix)))]
fn process_alive(_pid: u32) -> bool {
    true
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
/// dedicated ones a crashed test left behind. Returns how many this call removed.
///
/// This is the explicit cleanup; tests never call it. Running tests that use a removed container
/// fail, so run it between test runs. It is the only cleanup Forge offers: it filters by the Forge
/// label, never by name.
///
/// # Panics
///
/// Panics when Docker is unreachable or a removal fails.
pub async fn remove_test_containers() -> usize {
    remove_labelled(&[]).await
}

/// Removes the Forge-labelled containers that also match every Docker label filter in `also`
/// (the contract tests narrow to their own containers this way, so they never remove shared ones).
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
        if let (true, Some(id)) = (labelled, container.id)
            && remove_by_id(&docker, &id, RemoveMode::Force).await == Removal::Removed
        {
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

    fn impatient(unresponsive: Duration) -> Patience {
        Patience { unresponsive }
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
            remove_by_id(&docker().await, &id, RemoveMode::Force).await;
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
            pull_image(&docker, spec.image, spec.tag).await;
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
        remove_by_id(&docker().await, &original.container_id, RemoveMode::Force).await;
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

    /// A paused container is waited for and kept, never replaced: the ensure resumes once it is
    /// unpaused. The unpause happens after the ensure has seen it paused (a pause point), not
    /// after a sleep.
    #[tokio::test]
    async fn a_paused_container_is_waited_for_and_kept() {
        let spec = spec(&seed());
        let original = ensure_service(&spec).await;
        docker()
            .await
            .pause_container(&original.container_id)
            .await
            .expect("pause");
        let seen =
            crate::pause::Pause::arm(format!("docker.unresponsive:{}", spec.container_name()));
        let ensure = tokio::spawn({
            let spec = spec.clone();
            async move { ensure_service_with(&spec, impatient(Duration::from_mins(1))).await }
        });
        seen.reached().await;
        docker()
            .await
            .unpause_container(&original.container_id)
            .await
            .expect("unpause");
        seen.release();
        let endpoint = ensure.await.expect("ensure task");
        assert_eq!(endpoint, original);
        cleanup(&spec).await;
    }

    /// A paused container past the patience makes the ensure panic; it is not removed.
    #[tokio::test]
    async fn a_container_paused_too_long_panics_and_is_kept() {
        let spec = spec(&seed());
        let original = ensure_service(&spec).await;
        docker()
            .await
            .pause_container(&original.container_id)
            .await
            .expect("pause");
        let attempt = tokio::spawn({
            let spec = spec.clone();
            async move { ensure_service_with(&spec, impatient(Duration::from_secs(2))).await }
        })
        .await;
        let panic = attempt.expect_err("must panic").into_panic();
        let message = panic.downcast_ref::<String>().cloned().unwrap_or_default();
        assert!(
            message.contains("Paused") || message.contains("PAUSED"),
            "{message}"
        );
        assert!(exists(&original.container_id).await, "kept");
        docker()
            .await
            .unpause_container(&original.container_id)
            .await
            .expect("unpause");
        cleanup(&spec).await;
    }

    /// The per-process cache does not hand out a paused container: a lookup falls through to the
    /// ensure, which waits until it is unpaused, then returns the cached handle without rebuilding
    /// it.
    #[tokio::test]
    async fn the_service_cache_rechecks_a_paused_container() {
        static CACHE: ServiceCache<String> = ServiceCache::new();
        static INITS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let handle = |endpoint: ServiceEndpoint| async move {
            INITS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            endpoint.container_id
        };
        let spec = spec(&seed());
        let first = CACHE.get(&spec, handle).await;
        docker().await.pause_container(&first).await.expect("pause");
        assert!(!running_as(&spec.container_name(), &first).await);
        let seen =
            crate::pause::Pause::arm(format!("docker.unresponsive:{}", spec.container_name()));
        let lookup = tokio::spawn({
            let spec = spec.clone();
            async move { CACHE.get(&spec, handle).await }
        });
        // The lookup did not return the cached handle: it is waiting in the ensure.
        seen.reached().await;
        assert!(!lookup.is_finished());
        docker()
            .await
            .unpause_container(&first)
            .await
            .expect("unpause");
        seen.release();
        assert_eq!(lookup.await.expect("lookup"), first);
        assert_eq!(
            INITS.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "not rebuilt"
        );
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
        let refused =
            crate::pause::Pause::arm(format!("docker.unresponsive:{}", spec.container_name()));
        let ensure = tokio::spawn({
            let spec = spec.clone();
            async move { ensure_service_with(&spec, impatient(Duration::from_mins(1))).await }
        });
        // The ensure saw the refusal before the connection is freed.
        refused.reached().await;
        drop(only_client);
        refused.release();
        let endpoint = ensure.await.expect("ensure task");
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
        remove_by_id(&docker().await, &first.0, RemoveMode::Force).await;
        let second = CACHE.get(&spec, handle).await;
        assert_ne!(second.0, first.0, "a new container");
        assert_eq!(INITS.load(std::sync::atomic::Ordering::SeqCst), 2);
        cleanup(&spec).await;
    }

    /// While another process holds the lock (it is creating the container), an ensure waits for
    /// it and then uses that container.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_creator_holding_the_lock_is_waited_for() {
        let spec = spec(&seed());
        let lock = HostLock::acquire(&spec.container_name()).await;
        let planted = plant(
            &spec,
            forge_labels(&spec, &spec.fingerprint(), unix_now()),
            true,
            None,
            false,
        )
        .await;
        let busy = crate::pause::Pause::arm(format!("docker.lock_busy:{}", spec.container_name()));
        let ensure = tokio::spawn({
            let spec = spec.clone();
            async move { ensure_service(&spec).await }
        });
        // The ensure found the lock taken (it never judges the container mid-create).
        busy.reached().await;
        assert!(!ensure.is_finished(), "waits for the lock");
        docker()
            .await
            .start_container(&planted, None)
            .await
            .expect("start");
        drop(lock);
        busy.release();
        let endpoint = ensure.await.expect("ensure task");
        assert_eq!(endpoint.container_id, planted);
        cleanup(&spec).await;
    }

    /// A container created and never started, seen under the lock (its creator died), is
    /// replaced.
    #[tokio::test]
    async fn a_container_that_never_started_is_replaced() {
        let spec = spec(&seed());
        let planted = plant(
            &spec,
            forge_labels(&spec, &spec.fingerprint(), unix_now()),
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

    /// A container seen stopped under the lock but started before the removal (by something
    /// outside Forge's arbitration) is not removed: the ensure looks again and uses it.
    #[tokio::test]
    async fn a_container_started_while_being_replaced_is_kept() {
        let spec = spec(&seed());
        let planted = plant(
            &spec,
            forge_labels(&spec, &spec.fingerprint(), unix_now()),
            true,
            None,
            false,
        )
        .await;
        let replacing =
            crate::pause::Pause::arm(format!("docker.replacing:{}", spec.container_name()));
        let ensure = tokio::spawn({
            let spec = spec.clone();
            async move { ensure_service(&spec).await }
        });
        replacing.reached().await;
        docker()
            .await
            .start_container(&planted, None)
            .await
            .expect("start");
        replacing.release();
        let endpoint = ensure.await.expect("ensure task");
        assert_eq!(endpoint.container_id, planted);
        cleanup(&spec).await;
    }

    /// A process killed with SIGKILL between create and start leaves a created container and
    /// releases the lock (the operating system does); the next ensure replaces the container.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_creator_killed_mid_create_is_recovered_from() {
        const KILL_ENV: &str = "ASTER_FORGE_TEST_CHILD_KILLED_CREATE";
        if let Ok(seed) = std::env::var(KILL_ENV) {
            let spec = spec(&seed);
            let created =
                crate::pause::Pause::arm(format!("docker.created:{}", spec.container_name()));
            tokio::spawn(async move { ensure_service(&spec).await });
            created.reached().await;
            println!("FORGE_CREATED");
            std::future::pending::<()>().await;
        }
        let seed = seed();
        let exe = std::env::current_exe().expect("test binary");
        let mut child = tokio::process::Command::new(&exe)
            .args([
                "docker::tests::a_creator_killed_mid_create_is_recovered_from",
                "--exact",
                "--nocapture",
                "--test-threads",
                "1",
            ])
            .env(KILL_ENV, &seed)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn child test process");
        let mut stdout = tokio::io::BufReader::new(child.stdout.take().expect("stdout"));
        let mut line = String::new();
        loop {
            line.clear();
            let read = tokio::io::AsyncBufReadExt::read_line(&mut stdout, &mut line)
                .await
                .expect("child output");
            assert!(read > 0, "the child exited before creating the container");
            if line.contains("FORGE_CREATED") {
                break;
            }
        }
        child.start_kill().expect("SIGKILL");
        child.wait().await.expect("reap child");
        let spec = spec(&seed);
        let orphan = inspect_id(&spec.container_name())
            .await
            .expect("the killed creator left a container");
        let endpoint = ensure_service(&spec).await;
        assert_ne!(endpoint.container_id, orphan);
        assert!(!exists(&orphan).await);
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
        remove_by_id(&docker().await, &planted, RemoveMode::Force).await;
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
        remove_by_id(&docker().await, &foreign, RemoveMode::Force).await;
    }

    /// Several processes that all found the container missing end with exactly one container:
    /// each child stops where its lock-free inspect saw no container, and none goes on until all
    /// of them got there, so every one of them takes the create path.
    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_processes_converge_on_one_container() {
        const CHILDREN: usize = 4;
        const BARRIER_ENV: &str = "ASTER_FORGE_TEST_CHILD_BARRIER";
        if let Ok(seed) = std::env::var(CHILD_ENV) {
            let barrier = std::path::PathBuf::from(std::env::var(BARRIER_ENV).expect("barrier"));
            let spec = spec(&seed);
            let missing =
                crate::pause::Pause::arm(format!("docker.missing:{}", spec.container_name()));
            let ensure = tokio::spawn(async move { ensure_service(&spec).await });
            missing.reached().await;
            File::create(barrier.join(std::process::id().to_string())).expect("barrier entry");
            let until = tokio::time::Instant::now() + Duration::from_mins(1);
            while std::fs::read_dir(&barrier).expect("barrier").count() < CHILDREN {
                assert!(
                    tokio::time::Instant::now() < until,
                    "not every child saw the container missing"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            missing.release();
            let endpoint = ensure.await.expect("ensure");
            println!("FORGE_CONTAINER_ID={}", endpoint.container_id);
            return;
        }
        let seed = seed();
        let barrier = std::env::temp_dir().join(format!("aster-forge-test-barrier-{seed}"));
        std::fs::create_dir_all(&barrier).expect("barrier");
        let exe = std::env::current_exe().expect("test binary");
        let children: Vec<_> = (0..CHILDREN)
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
                    .env(BARRIER_ENV, &barrier)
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
        let _ = std::fs::remove_dir_all(&barrier);
        ids.sort();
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

    /// Inspection results for port 6379: `published` decides whether the port is in them.
    #[cfg(feature = "redis-core")]
    fn inspection(published: bool) -> ContainerInspectResponse {
        let binding = published.then(|| {
            vec![PortBinding {
                host_ip: Some("127.0.0.1".to_owned()),
                host_port: Some("49152".to_owned()),
            }]
        });
        ContainerInspectResponse {
            network_settings: Some(bollard::models::NetworkSettings {
                ports: Some(HashMap::from([("6379/tcp".to_owned(), binding)])),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// A port the daemon publishes late (the first inspections report none) is waited for.
    #[cfg(feature = "redis-core")]
    #[tokio::test]
    async fn a_port_published_late_is_waited_for() {
        let calls = std::cell::Cell::new(0_u32);
        let port = await_published_port(6379, Duration::from_secs(10), || {
            calls.set(calls.get() + 1);
            let published = calls.get() > 3;
            async move { Ok(inspection(published)) }
        })
        .await;
        assert_eq!(port, Ok(49152));
        assert_eq!(calls.get(), 4, "polled until published");
    }

    /// A port that is never published ends the wait with an error at its bound.
    #[cfg(feature = "redis-core")]
    #[tokio::test]
    async fn a_port_never_published_is_an_error() {
        let error = await_published_port(6379, Duration::from_millis(300), || async {
            Ok(inspection(false))
        })
        .await
        .expect_err("never published");
        assert!(error.contains("not published"), "{error}");
    }

    /// A dedicated container is removed when its guard drops.
    #[cfg(feature = "redis-core")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dedicated_container_is_removed_on_drop() {
        let container = DedicatedContainer::start("redis", "7-alpine", &[], 6379, None)
            .await
            .expect("dedicated container");
        let id = container.id().to_owned();
        assert!(exists(&id).await);
        drop(container);
        assert!(!exists(&id).await);
    }

    /// A dedicated container whose owner was killed is reclaimed by the next start.
    #[cfg(all(feature = "redis-core", unix))]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dedicated_container_of_a_killed_process_is_reclaimed() {
        const OWNER_ENV: &str = "ASTER_FORGE_TEST_CHILD_DEDICATED";
        if std::env::var_os(OWNER_ENV).is_some() {
            let container = DedicatedContainer::start("redis", "7-alpine", &[], 6379, None)
                .await
                .expect("dedicated container");
            println!("FORGE_DEDICATED={}", container.id());
            std::future::pending::<()>().await;
        }
        let exe = std::env::current_exe().expect("test binary");
        let mut child = tokio::process::Command::new(&exe)
            .args([
                "docker::tests::a_dedicated_container_of_a_killed_process_is_reclaimed",
                "--exact",
                "--nocapture",
                "--test-threads",
                "1",
            ])
            .env(OWNER_ENV, "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn child test process");
        let mut stdout = tokio::io::BufReader::new(child.stdout.take().expect("stdout"));
        let mut line = String::new();
        let orphan = loop {
            line.clear();
            let read = tokio::io::AsyncBufReadExt::read_line(&mut stdout, &mut line)
                .await
                .expect("child output");
            assert!(read > 0, "the child exited before starting its container");
            if let Some(id) = line.split("FORGE_DEDICATED=").nth(1) {
                break id.trim().to_owned();
            }
        };
        child.start_kill().expect("SIGKILL");
        child.wait().await.expect("reap child");
        assert!(exists(&orphan).await, "left behind by the crash");
        reclaim_dedicated(&docker().await, DEDICATED_MAX_AGE).await;
        assert!(!exists(&orphan).await, "reclaimed: its owner is gone");
    }
}
