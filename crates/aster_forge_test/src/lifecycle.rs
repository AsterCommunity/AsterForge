//! Lifecycle of reusable test containers: naming, labels, health checks, and reclamation.
//!
//! `PostgreSQL`, `MySQL`, and Redis run one shared, reusable container per checkout; Mailpit runs
//! one per suite (a slot partition), because clearing and counting act on the whole mailbox.
//! A shared container's name and labels are
//! derived from the checkout identity and a fingerprint of the container contract (image, ports,
//! environment, command, shared memory), so a contract change selects a new container instead of
//! silently reusing an incompatible one.
//!
//! Docker labels are immutable after creation, so the last-used time and the live test processes
//! of each container live in a per-user sidecar state file next to a per-container lock file:
//! `<temp dir>/aster-testcontainers-<uid>_lifecycle/<container>.{lock,json}`. Starting a shared
//! container holds its lock while it reclaims stale siblings, registers the current process,
//! health-checks the container, and recreates it when necessary. Reclaiming another container
//! requires a non-blocking acquisition of that container's lock plus the absence of live
//! registered processes, so a container that another test process is starting or using is
//! never removed.

use crate::suite::{CheckoutIdentity, stable_hash};
use crate::wait::wait_until;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::File;
use std::future::Future;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use testcontainers::bollard::Docker;
use testcontainers::bollard::errors::Error as DockerError;
use testcontainers::bollard::models::ContainerSummary;
use testcontainers::bollard::query_parameters::{
    ListContainersOptionsBuilder, RemoveContainerOptionsBuilder,
};
use testcontainers::{GenericImage, runners::AsyncRunner};

/// Builds a label key under the single namespace owned by `aster_forge_test`.
///
/// Docker label keys use the reverse-DNS prefix of the component that sets them. These labels
/// belong to Forge's test infrastructure, and some of them act as selectors (`managed` in the
/// documented cleanup command, the reclamation filters), so a component-scoped prefix keeps
/// another product's or tool's `com.astercosm.*` labels from ever matching them.
macro_rules! forge_test_label {
    ($key:literal) => {
        concat!("com.astercosm.forge.test.", $key)
    };
}

/// Label marking a container as managed by `aster_forge_test`.
pub(crate) const LABEL_MANAGED: &str = forge_test_label!("managed");
/// Label holding the stable hash of the git common directory.
pub(crate) const LABEL_REPOSITORY: &str = forge_test_label!("repository");
const LABEL_REPOSITORY_NAME: &str = forge_test_label!("repository-name");
const LABEL_CHECKOUT: &str = forge_test_label!("checkout");
const LABEL_CHECKOUT_PATH: &str = forge_test_label!("checkout-path");
const LABEL_BACKEND: &str = forge_test_label!("backend");
const LABEL_FINGERPRINT: &str = forge_test_label!("fingerprint");
const LABEL_LIFETIME: &str = forge_test_label!("lifetime");
const LABEL_OWNER_UID: &str = forge_test_label!("owner-uid");
/// Generation-independent slot of a shared container; keys its lifecycle lock and state.
const LABEL_SLOT: &str = forge_test_label!("slot");
/// Partition of a shared container (for example the suite of a Mailpit mailbox).
const LABEL_PARTITION: &str = forge_test_label!("partition");
/// Name generation of a shared container within its slot.
const LABEL_GENERATION: &str = forge_test_label!("generation");
/// Hash of the lifecycle state directory that coordinates a container. Processes with another
/// temp directory cannot see its lock or registrations, so they never reuse, reclaim, or remove
/// it.
const LABEL_STATE_DIR: &str = forge_test_label!("state-dir");
/// Process owning a dedicated container; a live owner protects it from reclamation.
const LABEL_OWNER_PID: &str = forge_test_label!("owner-pid");

/// Environment variable overriding the idle threshold in seconds (default 24 hours).
pub(crate) const IDLE_TTL_ENV: &str = "ASTER_TEST_CONTAINER_IDLE_TTL_SECS";
const DEFAULT_IDLE_TTL: Duration = Duration::from_hours(24);
/// Minimum spacing between reclamation scans of one shared container.
///
/// Nextest starts one process per test; scanning Docker for every process would serialize many
/// list calls behind the container lock without finding anything new.
const RECLAIM_INTERVAL_SECS: u64 = 60;
/// Readiness window for a running container found by name. It was ready when its creator
/// released the lock, so a long failure means it is broken rather than still booting.
const EXISTING_PROBE_WINDOW: Duration = Duration::from_secs(20);
/// Readiness window for a freshly created container, which may still pull or initialize.
const NEW_PROBE_WINDOW: Duration = Duration::from_mins(3);
const PROBE_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(5);
const PORT_PUBLISH_WINDOW: Duration = Duration::from_secs(30);
/// Part of every fingerprint; bump when naming, labels, or lifecycle state change shape.
const LIFECYCLE_FORMAT: &str = "4";
/// Interface shared containers publish on; part of every fingerprint.
const SHARED_BIND_ADDRESS: &str = "127.0.0.1";

/// Contract of one test container: image, published ports, environment, and command.
#[derive(Debug, Clone)]
pub(crate) struct ContainerSpec {
    pub(crate) backend: &'static str,
    pub(crate) image: &'static str,
    pub(crate) tag: &'static str,
    pub(crate) ports: Vec<u16>,
    pub(crate) env: Vec<(String, String)>,
    pub(crate) cmd: Vec<String>,
    pub(crate) shm_size: Option<u64>,
    /// Splits one backend into several shared containers of a checkout (for example one
    /// Mailpit mailbox per suite). Part of the slot but not of the fingerprint, so partitions
    /// never supersede each other.
    pub(crate) partition: Option<String>,
}

impl ContainerSpec {
    pub(crate) fn backend(&self) -> &'static str {
        self.backend
    }

    pub(crate) fn fingerprint(&self) -> String {
        stable_hash(
            format!(
                "{LIFECYCLE_FORMAT}|{}:{}|platform={}|ports={:?}|bind={SHARED_BIND_ADDRESS}|env={:?}|cmd={:?}|shm={:?}",
                self.image,
                self.tag,
                // A container of another requested architecture is a different contract.
                default_platform().unwrap_or_default(),
                self.ports,
                self.env,
                self.cmd,
                self.shm_size
            )
            .as_bytes(),
        )
    }
}

/// Host ports published for each container port of a running test container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PublishedPorts(Vec<(u16, u16)>);

impl PublishedPorts {
    /// Returns the host port published for `container_port`.
    ///
    /// # Panics
    ///
    /// Panics when the container spec did not declare `container_port`.
    pub(crate) fn host_port(&self, container_port: u16) -> u16 {
        self.0
            .iter()
            .find_map(|(container, host)| (*container == container_port).then_some(*host))
            .unwrap_or_else(|| panic!("test container does not publish port {container_port}"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lifetime {
    /// Reused across processes and runs; removed only by reclamation.
    Shared,
    /// Owned by one handle and removed when it drops.
    #[cfg(any(
        feature = "redis",
        feature = "redis-native-tls",
        feature = "postgres",
        feature = "postgres-native-tls",
        feature = "mysql",
        feature = "mysql-native-tls"
    ))]
    Dedicated,
}

impl Lifetime {
    fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            #[cfg(any(
                feature = "redis",
                feature = "redis-native-tls",
                feature = "postgres",
                feature = "postgres-native-tls",
                feature = "mysql",
                feature = "mysql-native-tls"
            ))]
            Self::Dedicated => "dedicated",
        }
    }
}

fn labels(
    checkout: &CheckoutIdentity,
    spec: &ContainerSpec,
    lifetime: Lifetime,
) -> Vec<(String, String)> {
    [
        (LABEL_MANAGED, "true".to_owned()),
        (LABEL_REPOSITORY, checkout.repository().to_owned()),
        (LABEL_REPOSITORY_NAME, checkout.repository_name().to_owned()),
        (LABEL_CHECKOUT, checkout.checkout().to_owned()),
        (LABEL_CHECKOUT_PATH, checkout.checkout_path().to_owned()),
        (LABEL_BACKEND, spec.backend().to_owned()),
        (LABEL_FINGERPRINT, spec.fingerprint()),
        (LABEL_LIFETIME, lifetime.as_str().to_owned()),
        (LABEL_OWNER_UID, owner_uid()),
        (LABEL_STATE_DIR, state_dir_id()),
        (LABEL_PARTITION, spec.partition.clone().unwrap_or_default()),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value))
    .collect()
}

/// Stable slot of the shared container for `spec` in `checkout`.
///
/// The slot keys the lifecycle lock and state. The container name is the slot plus the
/// generation recorded in that state, so every process agrees on the current name.
pub(crate) fn shared_container_slot(checkout: &CheckoutIdentity, spec: &ContainerSpec) -> String {
    let backend = spec.partition.as_ref().map_or_else(
        || spec.backend().to_owned(),
        |partition| format!("{}-{partition}", spec.backend()),
    );
    // The state directory is the coordination domain: processes with another temp directory
    // use other locks, so they also get their own containers instead of colliding on a name.
    format!(
        "aster-test-{}-{}-{backend}-{}-{}",
        checkout.repository_name(),
        &checkout.checkout()[..12],
        &spec.fingerprint()[..12],
        &state_dir_id()[..8]
    )
}

/// Container name of `slot` at `generation`; generation 0 is the bare slot.
pub(crate) fn generation_name(slot: &str, generation: u32) -> String {
    if generation == 0 {
        slot.to_owned()
    } else {
        format!("{slot}-g{generation}")
    }
}

/// Maximum fresh names tried for one slot in one start before giving up.
const MAX_CREATE_GENERATIONS: u32 = 3;

/// Returns the healthy shared container for `spec`, creating or recreating it when needed.
///
/// `probe` performs one readiness attempt against the published ports; it is retried with a
/// per-attempt timeout.
///
/// # Panics
///
/// Panics when Docker is unavailable, the container cannot be created or become ready, or a
/// running container fails its probes while other live test processes are registered on it.
pub(crate) async fn ensure_shared<P, Fut>(
    checkout: &CheckoutIdentity,
    spec: &ContainerSpec,
    probe: P,
) -> SharedContainer
where
    P: Fn(PublishedPorts) -> Fut,
    Fut: Future<Output = bool>,
{
    ensure_shared_with(checkout, spec, probe, idle_ttl(), |request| async move {
        create_container(&docker_client(), &request).await
    })
    .await
}

/// A healthy shared container: its published ports and Docker container id.
///
/// The id distinguishes a replaced container even when its host ports happen to be reused.
pub(crate) struct SharedContainer {
    pub(crate) ports: PublishedPorts,
    #[cfg_attr(
        not(any(
            feature = "postgres",
            feature = "postgres-native-tls",
            feature = "mysql",
            feature = "mysql-native-tls"
        )),
        expect(
            dead_code,
            reason = "only database containers use the id, as part of their fixture identity"
        )
    )]
    pub(crate) id: String,
}

/// Everything needed to create one container: its name, contract, labels, and the loopback
/// host ports reserved for it.
pub(crate) struct ContainerCreate {
    pub(crate) name: String,
    pub(crate) spec: ContainerSpec,
    pub(crate) labels: Vec<(String, String)>,
    pub(crate) host_ports: PublishedPorts,
}

/// Reserves one free loopback host port per container port of `spec`.
///
/// All listeners stay bound until every port is chosen, so the operating system cannot hand the
/// same port to two container ports of one request (Mailpit publishes SMTP and HTTP).
fn reserve_host_ports(spec: &ContainerSpec) -> PublishedPorts {
    let listeners = spec
        .ports
        .iter()
        .map(|_| {
            std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap_or_else(|error| {
                panic!("failed to reserve a test container host port: {error}")
            })
        })
        .collect::<Vec<_>>();
    PublishedPorts(
        spec.ports
            .iter()
            .zip(&listeners)
            .map(|(port, listener)| {
                let host_port = listener
                    .local_addr()
                    .unwrap_or_else(|error| {
                        panic!("failed to read a reserved test container host port: {error}")
                    })
                    .port();
                (*port, host_port)
            })
            .collect(),
    )
}

/// Platform requested through `DOCKER_DEFAULT_PLATFORM`, read like testcontainers does: a
/// blank value means the daemon default.
fn default_platform() -> Option<String> {
    std::env::var("DOCKER_DEFAULT_PLATFORM")
        .ok()
        .filter(|platform| !platform.trim().is_empty())
}

/// Whether a local image matches an `os/arch[/variant]` platform.
fn image_matches_platform(
    image: &testcontainers::bollard::models::ImageInspect,
    platform: &str,
) -> bool {
    let mut parts = platform.split('/');
    let (os, architecture, variant) = (parts.next(), parts.next(), parts.next());
    image.os.as_deref() == os
        && image.architecture.as_deref() == architecture
        && variant.is_none_or(|variant| image.variant.as_deref() == Some(variant))
}

/// Creates and starts a test container through the Docker API.
///
/// testcontainers publishes ports on every interface, and these containers (some without
/// authentication) would otherwise be reachable from the network, shared ones even after the
/// tests exit. Each port is therefore bound explicitly to `127.0.0.1` on its reserved host
/// port, which also survives a stop and an in-place restart, so users keep a valid endpoint.
///
/// # Errors
///
/// Returns the Docker error text when the image, create, or start step fails; the caller
/// removes a half-created container and retries with a new name and fresh ports.
pub(crate) async fn create_container(
    docker: &Docker,
    request: &ContainerCreate,
) -> Result<(), String> {
    let id = create_stopped_container(docker, request).await?;
    docker
        .start_container(&id, None)
        .await
        .map_err(|error| error.to_string())
}

/// Pulls the image if needed and creates the container without starting it; returns its id.
///
/// Separate from starting so a caller can take ownership of the id before awaiting the start.
async fn create_stopped_container(
    docker: &Docker,
    request: &ContainerCreate,
) -> Result<String, String> {
    use testcontainers::bollard::models::{ContainerCreateBody, HostConfig, PortBinding};
    use testcontainers::bollard::query_parameters::CreateContainerOptionsBuilder;
    let spec = &request.spec;
    let image = format!("{}:{}", spec.image, spec.tag);
    // Honour DOCKER_DEFAULT_PLATFORM for the cached image, the pull, and the create, as the
    // testcontainers runner does: a cached image of another architecture is pulled again
    // instead of being started silently.
    let platform = default_platform();
    let usable_local = docker.inspect_image(&image).await.is_ok_and(|local| {
        platform
            .as_deref()
            .is_none_or(|platform| image_matches_platform(&local, platform))
    });
    if !usable_local {
        // testcontainers' pull applies DOCKER_DEFAULT_PLATFORM itself.
        drop(
            GenericImage::new(spec.image, spec.tag)
                .pull_image()
                .await
                .map_err(|error| format!("failed to pull {image}: {error}"))?,
        );
    }
    let port_bindings = request
        .host_ports
        .0
        .iter()
        .map(|(container_port, host_port)| {
            (
                format!("{container_port}/tcp"),
                Some(vec![PortBinding {
                    host_ip: Some(SHARED_BIND_ADDRESS.to_owned()),
                    host_port: Some(host_port.to_string()),
                }]),
            )
        })
        .collect();
    let body = ContainerCreateBody {
        image: Some(image),
        env: Some(
            spec.env
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect(),
        ),
        cmd: (!spec.cmd.is_empty()).then(|| spec.cmd.clone()),
        labels: Some(request.labels.iter().cloned().collect()),
        exposed_ports: Some(
            spec.ports
                .iter()
                .map(|port| format!("{port}/tcp"))
                .collect(),
        ),
        host_config: Some(HostConfig {
            port_bindings: Some(port_bindings),
            shm_size: spec
                .shm_size
                .map(|bytes| i64::try_from(bytes).unwrap_or(i64::MAX)),
            ..HostConfig::default()
        }),
        ..ContainerCreateBody::default()
    };
    docker
        .create_container(
            Some(
                {
                    let options = CreateContainerOptionsBuilder::new().name(&request.name);
                    match platform.as_deref() {
                        Some(platform) => options.platform(platform),
                        None => options,
                    }
                }
                .build(),
            ),
            body,
        )
        .await
        .map(|created| created.id)
        .map_err(|error| error.to_string())
}

/// [`ensure_shared`] with an injectable create step, so tests can simulate Docker failures.
///
/// A failed create can leave a container in `Created` under the requested name, and Docker can
/// keep an orphan network endpoint with that name that only a daemon restart clears. Retrying
/// the same name then fails forever, so a failed create removes the half-created container,
/// advances the slot generation in the locked lifecycle state, and creates under the new name.
pub(crate) async fn ensure_shared_with<P, Fut, C, CFut>(
    checkout: &CheckoutIdentity,
    spec: &ContainerSpec,
    probe: P,
    idle_ttl: Duration,
    create: C,
) -> SharedContainer
where
    P: Fn(PublishedPorts) -> Fut,
    Fut: Future<Output = bool>,
    C: Fn(ContainerCreate) -> CFut,
    CFut: Future<Output = Result<(), String>>,
{
    let slot = shared_container_slot(checkout, spec);
    let docker = docker_client();
    let lock = LifecycleLock::acquire(&slot).await;
    let mut state = match lock.load() {
        LoadedState::Present(state) => state,
        LoadedState::Missing => LifecycleState::default(),
        // Overwriting unreadable state would forget which live processes use the container.
        LoadedState::Corrupt => panic!(
            "test container lifecycle state for {slot} is unreadable; stop its test processes \
             and delete {} to reset it",
            lifecycle_directory().describe(&lock.state_file)
        ),
    };
    state.prune_dead_processes();
    let now = unix_now();
    if now.abs_diff(state.last_reclaim_unix_secs) >= RECLAIM_INTERVAL_SECS {
        reclaim_stale(
            &docker,
            checkout,
            spec,
            (&slot, state.generation),
            now,
            idle_ttl,
            process_is_running,
        )
        .await;
        state.last_reclaim_unix_secs = now;
        lock.save(&state);
    }

    let name = generation_name(&slot, state.generation);
    if let Some(container) = reusable_ports(&docker, checkout, spec, &name, &probe, &state).await {
        // Register only once the endpoint is healthy: the lock protects a starting process,
        // the PID record protects a process that holds an endpoint.
        state.register(std::process::id(), unix_now());
        lock.save(&state);
        return container;
    }

    let mut failures = Vec::new();
    for _ in 0..MAX_CREATE_GENERATIONS {
        let name = generation_name(&slot, state.generation);
        let mut labels = labels(checkout, spec, Lifetime::Shared);
        labels.push((LABEL_SLOT.to_owned(), slot.clone()));
        labels.push((LABEL_GENERATION.to_owned(), state.generation.to_string()));
        let request = ContainerCreate {
            name: name.clone(),
            spec: spec.clone(),
            labels,
            host_ports: reserve_host_ports(spec),
        };
        match create(request).await {
            Ok(()) => {
                let ports = wait_for_published_ports(&docker, &name, spec).await;
                assert!(
                    probe_until(&probe, &ports, NEW_PROBE_WINDOW).await,
                    "shared test container {name} did not pass its readiness probe within {}s",
                    NEW_PROBE_WINDOW.as_secs()
                );
                let id = inspect_existing(&docker, &name)
                    .await
                    .and_then(|inspected| inspected.id)
                    .unwrap_or_else(|| panic!("shared test container {name} vanished after start"));
                tracing::info!(container = %name, "created shared test container");
                state.register(std::process::id(), unix_now());
                lock.save(&state);
                return SharedContainer { ports, id };
            }
            Err(error) => {
                tracing::warn!(
                    container = %name,
                    %error,
                    "failed to create shared test container; retrying under a new name"
                );
                // Only remove what this slot created; a foreign container holding the name is
                // left alone and simply skipped by the next generation.
                remove_owned(&docker, checkout, spec, &name, (LABEL_SLOT, &slot)).await;
                failures.push(format!("{name}: {error}"));
                state.generation = state.generation.wrapping_add(1);
                lock.save(&state);
            }
        }
    }
    panic!(
        "failed to create shared {} test container after {MAX_CREATE_GENERATIONS} names: {}",
        spec.backend(),
        failures.join("; ")
    );
}

/// Short identifier of this process instance, distinct across processes that reuse a PID.
#[cfg(any(
    feature = "redis",
    feature = "redis-native-tls",
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls"
))]
fn process_nonce() -> &'static str {
    static NONCE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NONCE.get_or_init(|| {
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        crate::suite::stable_hash(format!("{}-{started}", std::process::id()).as_bytes())[..8]
            .to_owned()
    })
}

#[cfg(any(
    feature = "redis",
    feature = "redis-native-tls",
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls"
))]
/// Starts a container owned by the returned handle, with fixed host ports so a stop and
/// restart keep the same endpoint. Docker removes it when the handle drops. Returns the handle,
/// its ports, and its unique container name.
///
/// # Panics
///
/// Panics when host ports cannot be reserved or the container does not become ready.
pub(crate) async fn start_dedicated<P, Fut>(
    checkout: &CheckoutIdentity,
    spec: &ContainerSpec,
    probe: P,
) -> (DedicatedContainer, PublishedPorts, String)
where
    P: Fn(PublishedPorts) -> Fut,
    Fut: Future<Output = bool>,
{
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let docker = docker_client();
    let owner_pid = std::process::id().to_string();
    let mut failures = Vec::new();
    let mut started = None;
    // A reserved port can be taken by another process before Docker binds it, so a failed
    // start removes the container and retries with freshly reserved ports. Host ports stay
    // explicit: Docker-assigned ports may change when a stopped container restarts.
    for _ in 0..MAX_CREATE_GENERATIONS {
        // The process nonce keeps names unique when a PID is reused: containers an earlier,
        // killed process with the same PID left behind must not collide with this one's.
        let name = format!(
            "aster-test-{}-{}-{}-dedicated-{}-{}-{}",
            checkout.repository_name(),
            &checkout.checkout()[..12],
            spec.backend(),
            owner_pid,
            process_nonce(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let mut labels = labels(checkout, spec, Lifetime::Dedicated);
        labels.push((LABEL_OWNER_PID.to_owned(), owner_pid.clone()));
        let request = ContainerCreate {
            name: name.clone(),
            spec: spec.clone(),
            labels,
            host_ports: reserve_host_ports(spec),
        };
        match create_stopped_container(&docker, &request).await {
            Ok(id) => {
                // Own the container before awaiting the start: if this future is cancelled or
                // the start fails, dropping the guard removes it.
                let container = DedicatedContainer {
                    id,
                    registry_files: Vec::new(),
                    server_files: None,
                };
                match docker.start_container(&container.id, None).await {
                    Ok(()) => {
                        started = Some((container, request.host_ports, name));
                        break;
                    }
                    Err(error) => failures.push(format!("{name}: {error}")),
                }
            }
            Err(error) => {
                // Nothing of ours exists under the name; a name conflict leaves the other
                // container alone.
                failures.push(format!("{name}: {error}"));
            }
        }
    }
    let Some((container, ports, name)) = started else {
        panic!(
            "failed to start dedicated {} test container: {}",
            spec.backend(),
            failures.join("; ")
        );
    };
    assert!(
        probe_until(&probe, &ports, NEW_PROBE_WINDOW).await,
        "dedicated {} test container did not pass its readiness probe within {}s",
        spec.backend(),
        NEW_PROBE_WINDOW.as_secs()
    );
    (container, ports, name)
}

/// Bounded capture of an exec's output: stdout up to a cap (the result), plus the true last
/// bytes of stdout and stderr for a failure report, even when stdout outgrew the cap.
#[cfg(test)]
struct BoundedExecOutput {
    limit: usize,
    tail: usize,
    stdout: Vec<u8>,
    stdout_truncated: bool,
    stdout_tail: std::collections::VecDeque<u8>,
    stderr_tail: std::collections::VecDeque<u8>,
}

#[cfg(test)]
impl BoundedExecOutput {
    fn new(limit: usize, tail: usize) -> Self {
        Self {
            limit,
            tail,
            stdout: Vec::new(),
            stdout_truncated: false,
            stdout_tail: std::collections::VecDeque::new(),
            stderr_tail: std::collections::VecDeque::new(),
        }
    }

    fn push_stdout(&mut self, message: &[u8]) {
        let room = self.limit.saturating_sub(self.stdout.len());
        self.stdout_truncated |= message.len() > room;
        self.stdout
            .extend_from_slice(&message[..message.len().min(room)]);
        Self::keep_tail(&mut self.stdout_tail, message, self.tail);
    }

    fn push_stderr(&mut self, message: &[u8]) {
        Self::keep_tail(&mut self.stderr_tail, message, self.tail);
    }

    fn keep_tail(tail: &mut std::collections::VecDeque<u8>, message: &[u8], limit: usize) {
        // Only the last `limit` bytes of a large message can survive.
        tail.extend(&message[message.len().saturating_sub(limit)..]);
        let excess = tail.len().saturating_sub(limit);
        tail.drain(..excess);
    }

    fn stdout_tail(&self) -> String {
        String::from_utf8_lossy(&self.stdout_tail.iter().copied().collect::<Vec<_>>()).into_owned()
    }

    fn stderr_tail(&self) -> String {
        String::from_utf8_lossy(&self.stderr_tail.iter().copied().collect::<Vec<_>>()).into_owned()
    }
}

/// Runs `cmd` in a container and returns its stdout; test support for inspecting a container.
///
/// # Panics
///
/// Panics when the exec cannot be created or started, or its output stream fails.
#[cfg(all(test, any(feature = "postgres", feature = "postgres-native-tls")))]
pub(crate) async fn exec_stdout(container: &str, cmd: &[&str]) -> String {
    const STDOUT_LIMIT_BYTES: usize = 1024 * 1024;
    const TAIL_BYTES: usize = 4096;
    use futures::StreamExt;
    use testcontainers::bollard::container::LogOutput;
    use testcontainers::bollard::exec::StartExecResults;
    use testcontainers::bollard::models::ExecConfig;
    let docker = docker_client();
    let exec = docker
        .create_exec(
            container,
            ExecConfig {
                attach_stdout: Some(true),
                attach_stderr: Some(true),
                cmd: Some(cmd.iter().map(|part| (*part).to_owned()).collect()),
                ..ExecConfig::default()
            },
        )
        .await
        .expect("exec should be created");
    let StartExecResults::Attached { mut output, .. } = docker
        .start_exec(&exec.id, None)
        .await
        .expect("exec should start")
    else {
        panic!("exec should attach to its output");
    };
    // Both streams are bounded: stdout is the result but capped, and only tails of both feed
    // a failure report.
    let mut captured = BoundedExecOutput::new(STDOUT_LIMIT_BYTES, TAIL_BYTES);
    while let Some(chunk) = output.next().await {
        let chunk = chunk.unwrap_or_else(|error| {
            panic!(
                "{cmd:?} output stream failed in {container}: {error}; stdout tail: {}; \
                 stderr tail: {}",
                captured.stdout_tail(),
                captured.stderr_tail()
            )
        });
        match chunk {
            LogOutput::StdOut { message } => captured.push_stdout(&message),
            LogOutput::StdErr { message } => captured.push_stderr(&message),
            _ => {}
        }
    }
    let exit_code = docker
        .inspect_exec(&exec.id)
        .await
        .expect("exec should be inspectable")
        .exit_code;
    assert_eq!(
        exit_code,
        Some(0),
        "{cmd:?} failed in {container}; stdout tail: {}; stderr tail: {}",
        captured.stdout_tail(),
        captured.stderr_tail()
    );
    assert!(
        !captured.stdout_truncated,
        "{cmd:?} wrote more than {STDOUT_LIMIT_BYTES} bytes to stdout"
    );
    String::from_utf8(captured.stdout).expect("exec output should be UTF-8")
}

#[cfg(any(
    feature = "redis",
    feature = "redis-native-tls",
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls"
))]
/// A dedicated container owned by one handle and removed (with its volumes) when it drops.
pub(crate) struct DedicatedContainer {
    id: String,
    /// Per-instance registry files removed together with the container.
    registry_files: Vec<std::path::PathBuf>,
    /// Directory and file-name prefix of this server's coordination files (name-lock shards,
    /// ownership and template records), removed together with the container.
    server_files: Option<(std::path::PathBuf, String)>,
}

#[cfg(any(
    feature = "redis",
    feature = "redis-native-tls",
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls"
))]
impl DedicatedContainer {
    #[cfg(any(
        feature = "postgres",
        feature = "postgres-native-tls",
        feature = "mysql",
        feature = "mysql-native-tls"
    ))]
    /// Removes the instance's registry files and the coordination files of `server` (its
    /// name-lock shards and ownership records) once the container is gone.
    pub(crate) fn remove_registry_on_drop(
        &mut self,
        suite: &crate::suite::TestContainerSuite,
        service: &str,
        server: &str,
    ) {
        self.registry_files = vec![suite.lock_path(service), suite.state_path(service)];
        let servers = crate::fixture::server_lock_suite(suite);
        let records = servers.fixture_state_path(server);
        let prefix = records
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".json"))
            .map(|name| format!("{name}-"));
        self.server_files = records
            .parent()
            .zip(prefix)
            .map(|(directory, prefix)| (directory.to_path_buf(), prefix));
    }

    #[cfg(any(
        feature = "postgres",
        feature = "postgres-native-tls",
        feature = "mysql",
        feature = "mysql-native-tls"
    ))]
    /// Docker id of the container.
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    #[cfg(any(feature = "redis", feature = "redis-native-tls"))]
    /// Stops the container immediately; its loopback host ports stay reserved for a restart.
    ///
    /// # Errors
    ///
    /// Returns the Docker error when the stop request fails.
    pub(crate) async fn stop(&self) -> Result<(), DockerError> {
        use testcontainers::bollard::query_parameters::StopContainerOptionsBuilder;
        docker_client()
            .stop_container(
                &self.id,
                Some(StopContainerOptionsBuilder::new().t(0).build()),
            )
            .await
    }

    #[cfg(any(feature = "redis", feature = "redis-native-tls"))]
    /// Starts a stopped container again on the same host ports.
    ///
    /// # Errors
    ///
    /// Returns the Docker error when the start request fails.
    pub(crate) async fn start(&self) -> Result<(), DockerError> {
        docker_client().start_container(&self.id, None).await
    }
}

#[cfg(any(
    feature = "redis",
    feature = "redis-native-tls",
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls"
))]
impl Drop for DedicatedContainer {
    // Best effort and panic-free: the handle may drop while a failing test unwinds. A
    // dedicated container that survives (for example after a killed process) loses the
    // protection of its owner PID and is reclaimed by the idle rule.
    fn drop(&mut self) {
        let id = std::mem::take(&mut self.id);
        let mut registry_files = std::mem::take(&mut self.registry_files);
        if let Some((directory, prefix)) = self.server_files.take() {
            registry_files.extend(files_with_prefix(&directory, &prefix));
        }
        let removal_id = id.clone();
        let removal = std::thread::Builder::new().spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| format!("could not build a removal runtime: {error}"))?;
            runtime
                .block_on(remove_container(&docker_client(), &removal_id))
                .map_err(|error| error.to_string())
        });
        settle_dedicated_removal(&id, removal, registry_files);
    }
}

/// Files directly in `directory` whose names start with `prefix`.
#[cfg(any(
    feature = "redis",
    feature = "redis-native-tls",
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls"
))]
pub(crate) fn files_with_prefix(
    directory: &std::path::Path,
    prefix: &str,
) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(prefix))
        })
        .map(|entry| entry.path())
        .collect()
}

/// Releases a dedicated container's registry files only after its removal is confirmed.
///
/// A missing container counts as removed (see `remove_container`). When the removal failed,
/// could not start, or panicked, the container may still exist and its registry still
/// describes the databases on it, so the files stay; the container itself is still found by
/// its labels and reclaimed once its owner PID is gone.
#[cfg(any(
    feature = "redis",
    feature = "redis-native-tls",
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls"
))]
fn settle_dedicated_removal(
    id: &str,
    removal: std::io::Result<std::thread::JoinHandle<Result<(), String>>>,
    registry_files: Vec<std::path::PathBuf>,
) -> bool {
    let outcome = match removal {
        Ok(removal) => removal
            .join()
            .unwrap_or_else(|_| Err("the removal thread panicked".to_owned())),
        Err(error) => Err(format!("could not spawn the removal thread: {error}")),
    };
    if let Err(error) = outcome {
        tracing::warn!(
            container = %id,
            %error,
            kept = ?registry_files,
            "failed to remove dedicated test container; keeping its registry files"
        );
        return false;
    }
    // The last handle is gone and so is the container, so nothing can still hold this
    // instance's registry lock; its files would otherwise accumulate, one pair per start.
    for file in registry_files {
        if let Err(error) = std::fs::remove_file(&file)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(file = %file.display(), %error, "failed to remove dedicated registry file");
        }
    }
    true
}

/// Waits until `probe` passes against `ports`, bounding each attempt.
pub(crate) async fn probe_until<P, Fut>(probe: &P, ports: &PublishedPorts, window: Duration) -> bool
where
    P: Fn(PublishedPorts) -> Fut,
    Fut: Future<Output = bool>,
{
    wait_until(window, Duration::from_millis(250), || async {
        tokio::time::timeout(PROBE_ATTEMPT_TIMEOUT, probe(ports.clone()))
            .await
            .unwrap_or(false)
    })
    .await
}

/// Health-checks an existing shared container; returns its ports when it can be reused.
///
/// A container is only ever removed when no live (or possibly live) test process is registered
/// on it; the current process counts, since an earlier handle may still hold the endpoint.
/// - Not running or missing a published port: without registered users it is removed and
///   recreated. With users it is restarted in place (Docker keeps its data) and reused when it
///   becomes healthy; otherwise startup fails and names the users.
/// - Running but failing its probes: removed without users, otherwise startup fails.
async fn reusable_ports<P, Fut>(
    docker: &Docker,
    checkout: &CheckoutIdentity,
    spec: &ContainerSpec,
    name: &str,
    probe: &P,
    state: &LifecycleState,
) -> Option<SharedContainer>
where
    P: Fn(PublishedPorts) -> Fut,
    Fut: Future<Output = bool>,
{
    let inspected = inspect_owned(docker, checkout, spec, name).await?;
    let id = inspected.id.clone().unwrap_or_else(|| name.to_owned());
    let health = healthy_ports(&inspected, spec, probe).await;
    // Liveness is evaluated after the (up to 20s) probe, so a user that exited meanwhile no
    // longer blocks recovery; running or unknown users still do.
    let users = state.live_processes();
    let reason = match health {
        Health::Healthy(ports) => return Some(SharedContainer { ports, id }),
        Health::Unusable(reason) if !users.is_empty() => {
            // Never delete under registered users; a restart in place is the only repair.
            tracing::warn!(container = %name, reason, ?users, "restarting unusable shared test container in place");
            // Shared containers bind fixed host ports, so registered users' endpoints stay valid
            // across a restart; a container that comes back on other ports is not reused.
            let configured = configured_ports(&inspected, spec);
            // `start` on a running container is a no-op (304) that would not restore a lost
            // port mapping, so a running container is restarted, by id, which re-applies its
            // HostConfig bindings; a stopped one is started.
            let running = inspected
                .state
                .as_ref()
                .and_then(|state| state.running)
                .unwrap_or(false);
            let repaired = if running {
                docker.restart_container(&id, None).await
            } else {
                docker.start_container(&id, None).await
            };
            if repaired.is_ok()
                && let Some(ports) = wait_for_published_ports_within(docker, name, spec).await
                && configured.as_ref() == Some(&ports)
                && probe_until(probe, &ports, NEW_PROBE_WINDOW).await
            {
                return Some(SharedContainer { ports, id });
            }
            panic!(
                "shared test container {name} is unusable ({reason}) and could not be restarted, \
                 while live test processes {users:?} are registered on it; refusing to recreate \
                 it under them"
            );
        }
        Health::Unusable(reason) | Health::FailedProbe(reason) => {
            assert!(
                users.is_empty(),
                "shared test container {name} {reason} for {}s while live test processes \
                 {users:?} are registered on it; refusing to recreate it under them",
                EXISTING_PROBE_WINDOW.as_secs()
            );
            reason
        }
    };
    tracing::warn!(container = %name, reason, "recreating unusable shared test container");
    // Remove the verified container by id: the name may have been reassigned meanwhile.
    remove_container(docker, &id)
        .await
        .unwrap_or_else(|error| panic!("failed to remove unusable test container {name}: {error}"));
    None
}

/// Result of health-checking an inspected container.
enum Health {
    Healthy(PublishedPorts),
    /// Stopped or missing a port mapping; nothing can be using it through Docker right now.
    Unusable(&'static str),
    /// Running with ports but not answering its service probe.
    FailedProbe(&'static str),
}

async fn healthy_ports<P, Fut>(
    inspected: &testcontainers::bollard::models::ContainerInspectResponse,
    spec: &ContainerSpec,
    probe: &P,
) -> Health
where
    P: Fn(PublishedPorts) -> Fut,
    Fut: Future<Output = bool>,
{
    let running = inspected
        .state
        .as_ref()
        .and_then(|state| state.running)
        .unwrap_or(false);
    if !running {
        return Health::Unusable("is not running");
    }
    let Some(ports) = inspected_ports(inspected, spec) else {
        return Health::Unusable("has no published port mapping");
    };
    if probe_until(probe, &ports, EXISTING_PROBE_WINDOW).await {
        Health::Healthy(ports)
    } else {
        Health::FailedProbe("failed its readiness probe")
    }
}

/// Inspects `name`, returning `None` when no container has that name.
///
/// # Panics
///
/// Panics when Docker cannot inspect the name for a reason other than its absence.
async fn inspect_existing(
    docker: &Docker,
    name: &str,
) -> Option<testcontainers::bollard::models::ContainerInspectResponse> {
    match docker.inspect_container(name, None).await {
        Ok(inspected) => Some(inspected),
        Err(error) if is_not_found(&error) => None,
        Err(error) => panic!("failed to inspect test container {name}: {error}"),
    }
}

fn inspected_label<'a>(
    inspected: &'a testcontainers::bollard::models::ContainerInspectResponse,
    key: &str,
) -> Option<&'a str> {
    inspected
        .config
        .as_ref()?
        .labels
        .as_ref()?
        .get(key)
        .map(String::as_str)
}

/// Whether a container is managed by this lifecycle for this repository, backend, and user,
/// and coordinated through this process's lifecycle state directory.
fn is_owned(
    inspected: &testcontainers::bollard::models::ContainerInspectResponse,
    checkout: &CheckoutIdentity,
    spec: &ContainerSpec,
) -> bool {
    inspected_label(inspected, LABEL_MANAGED) == Some("true")
        && inspected_label(inspected, LABEL_REPOSITORY) == Some(checkout.repository())
        && inspected_label(inspected, LABEL_BACKEND) == Some(spec.backend())
        && inspected_label(inspected, LABEL_OWNER_UID) == Some(owner_uid().as_str())
        && inspected_label(inspected, LABEL_STATE_DIR) == Some(state_dir_id().as_str())
}

/// Removes the container under `name` only when it is managed by this lifecycle and its label
/// `key` equals `value`; removal goes by container id so a renamed or replaced container under
/// the same name is never hit.
async fn remove_owned(
    docker: &Docker,
    checkout: &CheckoutIdentity,
    spec: &ContainerSpec,
    name: &str,
    (key, value): (&str, &str),
) {
    // Cleanup must not abort the bounded create retries: an inspect failure removes nothing.
    let inspected = match docker.inspect_container(name, None).await {
        Ok(inspected) => inspected,
        Err(error) if is_not_found(&error) => return,
        Err(error) => {
            tracing::warn!(container = %name, %error, "failed to inspect half-created test container");
            return;
        }
    };
    let Some(id) = inspected.id.as_deref() else {
        return;
    };
    if !is_owned(&inspected, checkout, spec) || inspected_label(&inspected, key) != Some(value) {
        return;
    }
    if let Err(error) = remove_container(docker, id).await {
        tracing::warn!(container = %name, %error, "failed to remove half-created test container");
    }
}

/// Inspects `name`, returning `None` when it does not exist.
///
/// # Panics
///
/// Panics when a container with this name exists but was not created by this lifecycle for
/// the same repository, backend, and user: it is neither reused nor removed.
async fn inspect_owned(
    docker: &Docker,
    checkout: &CheckoutIdentity,
    spec: &ContainerSpec,
    name: &str,
) -> Option<testcontainers::bollard::models::ContainerInspectResponse> {
    let inspected = inspect_existing(docker, name).await?;
    assert!(
        is_owned(&inspected, checkout, spec),
        "container {name} exists but is not a managed {} test container of this repository; \
         refusing to reuse or remove it",
        spec.backend()
    );
    Some(inspected)
}

/// Host ports a container was created with (`HostConfig.PortBindings`), available even while
/// it is stopped. `None` when any binding leaves the host port to Docker.
fn configured_ports(
    inspected: &testcontainers::bollard::models::ContainerInspectResponse,
    spec: &ContainerSpec,
) -> Option<PublishedPorts> {
    let bindings = inspected.host_config.as_ref()?.port_bindings.as_ref()?;
    spec.ports
        .iter()
        .map(|port| {
            let host_port = bindings
                .get(&format!("{port}/tcp"))?
                .as_ref()?
                .iter()
                .find_map(|binding| binding.host_port.as_deref()?.parse::<u16>().ok())
                .filter(|host_port| *host_port != 0)?;
            Some((*port, host_port))
        })
        .collect::<Option<Vec<_>>>()
        .map(PublishedPorts)
}

fn inspected_ports(
    inspected: &testcontainers::bollard::models::ContainerInspectResponse,
    spec: &ContainerSpec,
) -> Option<PublishedPorts> {
    let published = inspected.network_settings.as_ref()?.ports.as_ref()?;
    spec.ports
        .iter()
        .map(|port| {
            let host_port = published
                .get(&format!("{port}/tcp"))?
                .as_ref()?
                .iter()
                .find_map(|binding| binding.host_port.as_deref()?.parse::<u16>().ok())
                .filter(|host_port| *host_port != 0)?;
            Some((*port, host_port))
        })
        .collect::<Option<Vec<_>>>()
        .map(PublishedPorts)
}

async fn wait_for_published_ports(
    docker: &Docker,
    name: &str,
    spec: &ContainerSpec,
) -> PublishedPorts {
    wait_for_published_ports_within(docker, name, spec)
        .await
        .unwrap_or_else(|| {
            panic!(
                "shared test container {name} did not publish its ports within {}s",
                PORT_PUBLISH_WINDOW.as_secs()
            )
        })
}

/// Waits up to [`PORT_PUBLISH_WINDOW`] for every spec port to be published.
async fn wait_for_published_ports_within(
    docker: &Docker,
    name: &str,
    spec: &ContainerSpec,
) -> Option<PublishedPorts> {
    // Docker may report a started container before it publishes NetworkSettings.Ports. The
    // shared deadline helper bounds every inspect and sleep and discards a mapping observed at
    // or after the deadline (`timeout_at` alone would poll the inspect before its timer).
    crate::wait::wait_for(PORT_PUBLISH_WINDOW, Duration::from_millis(100), || async {
        docker
            .inspect_container(name, None)
            .await
            .ok()
            .and_then(|inspected| inspected_ports(&inspected, spec))
    })
    .await
}

/// Why a candidate container is reclaimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReclaimReason {
    /// A shared container of this checkout and backend built from an older contract.
    SupersededFingerprint,
    /// An earlier generation of the caller's own slot, left behind by a failed create.
    AbandonedGeneration,
    /// Unused for at least the idle threshold.
    Idle { idle_secs: u64 },
}

/// Label view of a listed container.
#[derive(Debug, Clone)]
struct Candidate {
    id: String,
    name: String,
    /// Lifecycle lock key: the slot label of shared containers, otherwise the name.
    slot: String,
    checkout: Option<String>,
    fingerprint: Option<String>,
    partition: Option<String>,
    /// Generation label of a shared container; absent on dedicated or unlabeled containers.
    generation: Option<u32>,
    lifetime: Option<String>,
    owner_pid: Option<u32>,
    created_unix_secs: Option<u64>,
}

impl Candidate {
    fn from_summary(summary: ContainerSummary) -> Option<Self> {
        let name = summary
            .names?
            .into_iter()
            .next()?
            .trim_start_matches('/')
            .to_owned();
        let mut labels = summary.labels.unwrap_or_default();
        let slot = labels.remove(LABEL_SLOT).unwrap_or_else(|| name.clone());
        Some(Self {
            id: summary.id?,
            name,
            slot,
            checkout: labels.remove(LABEL_CHECKOUT),
            fingerprint: labels.remove(LABEL_FINGERPRINT),
            partition: labels
                .remove(LABEL_PARTITION)
                .filter(|partition| !partition.is_empty()),
            generation: labels
                .remove(LABEL_GENERATION)
                .and_then(|generation| generation.parse().ok()),
            lifetime: labels.remove(LABEL_LIFETIME),
            owner_pid: labels
                .remove(LABEL_OWNER_PID)
                .and_then(|pid| pid.parse().ok()),
            created_unix_secs: summary
                .created
                .and_then(|created| u64::try_from(created).ok()),
        })
    }
}

/// Decides whether an unlocked candidate is reclaimed.
///
/// A live registered process, or the live owner of a dedicated container, always protects it. Otherwise a shared container of the
/// same checkout with another fingerprint is superseded, and any container whose last use (or
/// creation, without lifecycle state) is older than `idle_ttl` is idle.
fn reclaim_reason(
    candidate: &Candidate,
    checkout: &CheckoutIdentity,
    (fingerprint, partition): (&str, &str),
    state: Option<&LifecycleState>,
    now: u64,
    idle_ttl: Duration,
    is_running: impl Fn(u32) -> bool,
) -> Option<ReclaimReason> {
    if state.is_some_and(|state| state.pids.iter().any(|pid| is_running(*pid)))
        || candidate.owner_pid.is_some_and(&is_running)
    {
        return None;
    }
    // Partitions (for example per-suite Mailpit mailboxes) are separate slots: an old-contract
    // container of another partition only ages out.
    if candidate.lifetime.as_deref() == Some(Lifetime::Shared.as_str())
        && candidate.checkout.as_deref() == Some(checkout.checkout())
        && candidate.partition.as_deref().unwrap_or_default() == partition
        && candidate.fingerprint.as_deref() != Some(fingerprint)
    {
        return Some(ReclaimReason::SupersededFingerprint);
    }
    let last_used = state
        .map(|state| state.last_used_unix_secs)
        .filter(|last_used| *last_used > 0)
        .or(candidate.created_unix_secs)?;
    let idle_secs = now.saturating_sub(last_used);
    (idle_secs >= idle_ttl.as_secs()).then_some(ReclaimReason::Idle { idle_secs })
}

/// Removes stale containers of this repository, backend, and user.
///
/// The scan is scoped by labels, so it only sees containers created by this lifecycle. Failures
/// are logged: reclamation is housekeeping and must not fail the test that triggered it.
async fn reclaim_stale(
    docker: &Docker,
    checkout: &CheckoutIdentity,
    spec: &ContainerSpec,
    (own_slot, own_generation): (&str, u32),
    now: u64,
    idle_ttl: Duration,
    is_running: impl Fn(u32) -> bool + Copy,
) {
    let filters = HashMap::from([(
        "label",
        vec![
            format!("{LABEL_MANAGED}=true"),
            format!("{LABEL_REPOSITORY}={}", checkout.repository()),
            format!("{LABEL_BACKEND}={}", spec.backend()),
            format!("{LABEL_OWNER_UID}={}", owner_uid()),
            format!("{LABEL_STATE_DIR}={}", state_dir_id()),
        ],
    )]);
    let options = ListContainersOptionsBuilder::new()
        .all(true)
        .filters(&filters)
        .build();
    let containers = match docker.list_containers(Some(options)).await {
        Ok(containers) => containers,
        Err(error) => {
            tracing::warn!(%error, "failed to list test containers for reclamation");
            return;
        }
    };
    let fingerprint = spec.fingerprint();
    let judge = |candidate: &Candidate, state: Option<&LifecycleState>| {
        reclaim_reason(
            candidate,
            checkout,
            (&fingerprint, spec.partition.as_deref().unwrap_or_default()),
            state,
            now,
            idle_ttl,
            is_running,
        )
    };
    for candidate in containers.into_iter().filter_map(Candidate::from_summary) {
        if candidate.slot == own_slot {
            // The caller holds this slot's lock. Only a generation strictly older than the one
            // the state records is provably abandoned (a failed create whose cleanup failed).
            // A missing or newer generation label means the state may be stale, so the
            // container is left for the regular checks.
            if candidate
                .generation
                .is_some_and(|generation| generation < own_generation)
            {
                reclaim(docker, &candidate, ReclaimReason::AbandonedGeneration).await;
            }
            continue;
        }
        // Dedicated containers have no lifecycle state or lock: their owner PID label protects
        // them, so they are judged without creating a lock file per container ever seen.
        if candidate.lifetime.as_deref() == Some("dedicated") {
            if let Some(reason) = judge(&candidate, None) {
                reclaim(docker, &candidate, reason).await;
            }
            continue;
        }
        reclaim_shared_candidate(docker, &candidate, &judge).await;
    }
}

/// Judges one shared container of another slot under that slot's lock.
async fn reclaim_shared_candidate(
    docker: &Docker,
    candidate: &Candidate,
    judge: &impl Fn(&Candidate, Option<&LifecycleState>) -> Option<ReclaimReason>,
) {
    // A held lock means another process is starting or health-checking this container.
    let lock = match LifecycleLock::try_acquire(&candidate.slot) {
        Ok(Some(lock)) => lock,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(container = %candidate.name, %error, "skipping test container with unusable lifecycle lock");
            return;
        }
    };
    // The list was taken before the lock. If the name now belongs to another instance (the
    // listed one was replaced meanwhile), the slot's state describes that replacement: neither
    // remove anything nor reset its state. A vanished container needs nothing either.
    match docker.inspect_container(&candidate.name, None).await {
        Ok(current) if current.id.as_deref() == Some(candidate.id.as_str()) => {}
        Ok(_) => return,
        Err(error) if is_not_found(&error) => return,
        Err(error) => {
            tracing::warn!(container = %candidate.name, %error, "skipping test container that could not be re-inspected");
            return;
        }
    }
    let state = match lock.load() {
        LoadedState::Present(state) => Some(state),
        LoadedState::Missing => None,
        // Unknown users: keep the container rather than guess.
        LoadedState::Corrupt => return,
    };
    // The list was taken before the lock; the slot may have moved to a newer generation since.
    // A generation strictly older than the recorded one is abandoned and goes without touching
    // the slot's state, which describes the current generation. A missing, equal, or newer
    // label goes through the regular checks.
    let state_generation = state.as_ref().map_or(0, |state| state.generation);
    let current = generation_name(&candidate.slot, state_generation);
    if candidate.name != current
        && candidate
            .generation
            .is_some_and(|generation| generation < state_generation)
    {
        reclaim(docker, candidate, ReclaimReason::AbandonedGeneration).await;
        return;
    }
    let Some(reason) = judge(candidate, state.as_ref()) else {
        return;
    };
    // Reset the slot only when the removed container is the one its state describes. Keep the
    // generation: an earlier name may still collide with an orphan network endpoint when the
    // slot is created again.
    if reclaim(docker, candidate, reason).await
        && candidate.name == current
        && let Err(error) = lock.try_save(&LifecycleState {
            generation: state_generation,
            ..LifecycleState::default()
        })
    {
        tracing::warn!(container = %candidate.name, %error, "failed to reset reclaimed test container state");
    }
}

/// Removes a reclaimed container and logs the outcome; returns whether it is gone.
async fn reclaim(docker: &Docker, candidate: &Candidate, reason: ReclaimReason) -> bool {
    match remove_container(docker, &candidate.id).await {
        Ok(()) => {
            tracing::info!(container = %candidate.name, ?reason, "reclaimed test container");
            true
        }
        Err(error) => {
            tracing::warn!(container = %candidate.name, %error, "failed to reclaim test container");
            false
        }
    }
}

/// Removes a container and its anonymous volumes; a missing container counts as removed.
async fn remove_container(docker: &Docker, id_or_name: &str) -> Result<(), DockerError> {
    let options = RemoveContainerOptionsBuilder::new()
        .force(true)
        .v(true)
        .build();
    match docker.remove_container(id_or_name, Some(options)).await {
        Err(error) if !is_not_found(&error) => Err(error),
        _ => Ok(()),
    }
}

fn is_not_found(error: &DockerError) -> bool {
    matches!(
        error,
        DockerError::DockerResponseServerError {
            status_code: 404,
            ..
        }
    )
}

/// Connects exactly as testcontainers 0.28 does without its `properties-config` feature, so
/// lifecycle inspection and dedicated-container creation always talk to the same daemon.
///
/// This mirrors only that resolution order. If a crate in the dependency graph ever enables
/// `properties-config`, testcontainers would also honour `tc.host` from
/// `~/.testcontainers.properties`; this client must then switch to the client testcontainers
/// itself resolves so the two paths keep sharing one configuration.
///
/// The host is `DOCKER_HOST`, then the standard and rootless Unix sockets. `https` hosts use
/// TLS; `tcp`/`http` hosts use TLS only when `DOCKER_TLS_VERIFY` is `1` (any other value means
/// plain HTTP), with `key.pem`, `cert.pem`, and `ca.pem` from `DOCKER_CERT_PATH`.
fn docker_client() -> Docker {
    const TIMEOUT_SECS: u64 = 120;
    let host = configured_docker_host(std::env::var("DOCKER_HOST").ok())
        .or_else(default_docker_socket)
        .unwrap_or_else(|| {
            if cfg!(windows) {
                "npipe:////./pipe/docker_engine".to_owned()
            } else {
                "unix:///var/run/docker.sock".to_owned()
            }
        });
    assert!(
        daemon_shares_loopback(&host),
        "Docker host {host} is remote: test containers publish their ports on the daemon's \
         127.0.0.1 and readiness probes connect to this process's 127.0.0.1, so only a daemon \
         on this machine (Unix socket, named pipe, or a loopback tcp/http address) is supported"
    );
    let scheme = host.split_once("://").map_or("", |(scheme, _)| scheme);
    let tls = scheme == "https"
        || (matches!(scheme, "tcp" | "http")
            && std::env::var("DOCKER_TLS_VERIFY").is_ok_and(|value| value == "1"));
    let version = testcontainers::bollard::API_DEFAULT_VERSION;
    let connected = if tls {
        let cert_path = std::env::var_os("DOCKER_CERT_PATH").map_or_else(
            || panic!("DOCKER_CERT_PATH is required for TLS Docker host {host}"),
            std::path::PathBuf::from,
        );
        Docker::connect_with_ssl(
            &host,
            &cert_path.join("key.pem"),
            &cert_path.join("cert.pem"),
            &cert_path.join("ca.pem"),
            TIMEOUT_SECS,
            version,
        )
    } else {
        match scheme {
            "tcp" | "http" => Docker::connect_with_http(&host, TIMEOUT_SECS, version),
            #[cfg(unix)]
            "unix" => Docker::connect_with_unix(&host, TIMEOUT_SECS, version),
            #[cfg(windows)]
            "npipe" => Docker::connect_with_named_pipe(&host, TIMEOUT_SECS, version),
            _ => Err(DockerError::UnsupportedURISchemeError { uri: host.clone() }),
        }
    };
    connected.unwrap_or_else(|error| panic!("failed to connect to Docker at {host}: {error}"))
}

/// The `DOCKER_HOST` override, if any.
///
/// An empty value is refused rather than treated as unset: testcontainers 0.28 keeps it and
/// would fail to pull images with it, while this client would still create containers.
fn configured_docker_host(value: Option<String>) -> Option<String> {
    value.inspect(|host| {
        assert!(
            !host.trim().is_empty(),
            "DOCKER_HOST is set but empty; unset it to use the default Docker socket"
        );
    })
}

/// Whether a Docker host shares this process's loopback interface.
///
/// Ports are published on the daemon's `127.0.0.1` and probed on ours, so a daemon reached
/// over the network would accept the containers and then never pass a readiness probe.
fn daemon_shares_loopback(host: &str) -> bool {
    let Some((scheme, rest)) = host.split_once("://") else {
        return false;
    };
    match scheme {
        "unix" | "npipe" => true,
        "tcp" | "http" | "https" => {
            let authority = rest.split('/').next().unwrap_or_default();
            let name = if let Some(bracketed) = authority.strip_prefix('[') {
                bracketed.split(']').next().unwrap_or_default()
            } else {
                authority
                    .rsplit_once(':')
                    .map_or(authority, |(name, _)| name)
            };
            name.eq_ignore_ascii_case("localhost")
                || name
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|address| address.is_loopback())
        }
        _ => false,
    }
}

fn default_docker_socket() -> Option<String> {
    if !cfg!(unix) {
        return None;
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from);
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    [
        Some(std::path::PathBuf::from("/var/run/docker.sock")),
        runtime.map(|dir| dir.join(".docker/run/docker.sock")),
        home.as_ref().map(|dir| dir.join(".docker/run/docker.sock")),
        home.map(|dir| dir.join(".docker/desktop/docker.sock")),
    ]
    .into_iter()
    .flatten()
    .find(|path| path.exists())
    .map(|path| format!("unix://{}", path.display()))
}

/// Idle threshold from [`IDLE_TTL_ENV`], defaulting to 24 hours.
///
/// # Panics
///
/// Panics when the variable is set to something other than a whole number of seconds.
fn idle_ttl() -> Duration {
    parse_idle_ttl(std::env::var(IDLE_TTL_ENV).ok().as_deref())
}

fn parse_idle_ttl(raw: Option<&str>) -> Duration {
    raw.map(str::trim)
        .filter(|raw| !raw.is_empty())
        .map_or(DEFAULT_IDLE_TTL, |raw| {
            Duration::from_secs(raw.parse().unwrap_or_else(|_| {
                panic!("{IDLE_TTL_ENV} must be a whole number of seconds, got {raw:?}")
            }))
        })
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Stable id of this process's lifecycle state directory.
fn state_dir_id() -> String {
    stable_hash(lifecycle_directory().path.as_os_str().as_encoded_bytes())
}

fn owner_uid() -> String {
    #[cfg(unix)]
    {
        rustix::process::geteuid().as_raw().to_string()
    }
    #[cfg(not(unix))]
    {
        std::env::var("USERNAME").unwrap_or_else(|_| "unknown".to_owned())
    }
}

/// Whether `pid` may still use a container: running, or liveness unknown.
fn process_is_running(pid: u32) -> bool {
    crate::state::process_state(pid).may_be_running()
}

/// Last use and registered test processes of one container.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
struct LifecycleState {
    #[serde(default)]
    last_used_unix_secs: u64,
    #[serde(default)]
    last_reclaim_unix_secs: u64,
    #[serde(default)]
    pids: Vec<u32>,
    /// Name generation of the slot; advanced when a create under the current name fails.
    #[serde(default)]
    generation: u32,
}

impl LifecycleState {
    fn register(&mut self, pid: u32, now: u64) {
        if !self.pids.contains(&pid) {
            self.pids.push(pid);
        }
        self.pids.sort_unstable();
        self.last_used_unix_secs = now;
    }

    fn prune_dead_processes(&mut self) {
        self.pids.retain(|pid| process_is_running(*pid));
    }

    fn live_processes(&self) -> Vec<u32> {
        self.pids
            .iter()
            .copied()
            .filter(|candidate| process_is_running(*candidate))
            .collect()
    }
}

enum LoadedState {
    Missing,
    Present(LifecycleState),
    Corrupt,
}

/// Per-user directory holding lifecycle locks and state of all managed containers.
struct LifecycleDirectory {
    #[cfg(unix)]
    directory: aster_forge_utils::state_directory::StateDirectory,
    path: std::path::PathBuf,
}

fn lifecycle_directory() -> &'static LifecycleDirectory {
    static DIRECTORY: OnceLock<LifecycleDirectory> = OnceLock::new();
    DIRECTORY.get_or_init(|| {
        // Suite names cannot contain '_', so this never collides with a suite state directory.
        #[cfg(unix)]
        {
            let path = std::env::temp_dir().join(format!(
                "aster-testcontainers-{}_lifecycle",
                rustix::process::geteuid().as_raw()
            ));
            LifecycleDirectory {
                directory: aster_forge_utils::state_directory::StateDirectory::open(&path)
                    .unwrap_or_else(|error| {
                        panic!(
                            "unsafe test lifecycle directory {}: {error}",
                            path.display()
                        )
                    }),
                path,
            }
        }
        #[cfg(not(unix))]
        {
            let path = std::env::temp_dir().join("aster-testcontainers_lifecycle");
            std::fs::create_dir_all(&path).unwrap_or_else(|error| {
                panic!(
                    "failed to create test lifecycle directory {}: {error}",
                    path.display()
                )
            });
            LifecycleDirectory { path }
        }
    })
}

impl LifecycleDirectory {
    fn open_lock(&self, file_name: &str) -> std::io::Result<File> {
        #[cfg(unix)]
        {
            self.directory.open_lock(file_name)
        }
        #[cfg(not(unix))]
        {
            std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(self.path.join(file_name))
        }
    }

    fn read(&self, file_name: &str) -> std::io::Result<Vec<u8>> {
        #[cfg(unix)]
        {
            self.directory.read(file_name, 1024 * 1024)
        }
        #[cfg(not(unix))]
        {
            std::fs::read(self.path.join(file_name))
        }
    }

    /// Replaces a state file atomically: a writer killed midway never leaves a truncated file
    /// that a later reader would mistake for missing state.
    fn write(&self, file_name: &str, bytes: &[u8]) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            self.directory.atomic_write(file_name, bytes)
        }
        #[cfg(not(unix))]
        {
            use std::io::Write;
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let temporary = self.path.join(format!(
                "{file_name}.tmp-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temporary)?;
            let written = file.write_all(bytes).and_then(|()| file.sync_all());
            drop(file);
            // `std::fs::rename` replaces an existing destination on Windows.
            let result =
                written.and_then(|()| std::fs::rename(&temporary, self.path.join(file_name)));
            if result.is_err() {
                let _ = std::fs::remove_file(&temporary);
            }
            result
        }
    }

    /// Path of a lifecycle file, for diagnostics.
    fn describe(&self, file_name: &str) -> String {
        self.path.join(file_name).display().to_string()
    }
}

/// Exclusive cross-process lock over one container's lifecycle state.
struct LifecycleLock {
    _file: File,
    state_file: String,
}

impl LifecycleLock {
    /// Tries the lock without waiting: `Ok(None)` when another process holds it.
    ///
    /// # Errors
    ///
    /// Returns an error for unsafe names or when the lock file cannot be opened or locked.
    fn try_acquire(container: &str) -> Result<Option<Self>, String> {
        if container.is_empty()
            || container.starts_with('.')
            || !container
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            return Err(format!(
                "test container name is not a safe state file name: {container:?}"
            ));
        }
        let file = lifecycle_directory()
            .open_lock(&format!("{container}.lock"))
            .map_err(|error| format!("unsafe test lifecycle lock for {container}: {error}"))?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(Self {
                _file: file,
                state_file: format!("{container}.json"),
            })),
            Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                Ok(None)
            }
            Err(error) => Err(format!(
                "failed to lock test lifecycle state for {container}: {error}"
            )),
        }
    }

    /// Waits without blocking the async runtime, so concurrent starts in one process (each
    /// with its own lock file description) cannot deadlock a current-thread runtime.
    ///
    /// # Panics
    ///
    /// Panics when the lock cannot be opened or locked.
    async fn acquire(container: &str) -> Self {
        loop {
            match Self::try_acquire(container) {
                Ok(Some(lock)) => return lock,
                Ok(None) => tokio::time::sleep(Duration::from_millis(25)).await,
                Err(error) => panic!("{error}"),
            }
        }
    }

    fn load(&self) -> LoadedState {
        match lifecycle_directory().read(&self.state_file) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).map_or(LoadedState::Corrupt, LoadedState::Present)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => LoadedState::Missing,
            Err(_) => LoadedState::Corrupt,
        }
    }

    fn try_save(&self, state: &LifecycleState) -> std::io::Result<()> {
        let bytes = serde_json::to_vec(state).map_err(std::io::Error::other)?;
        lifecycle_directory().write(&self.state_file, &bytes)
    }

    /// # Panics
    ///
    /// Panics when the state cannot be written.
    fn save(&self, state: &LifecycleState) {
        self.try_save(state).unwrap_or_else(|error| {
            panic!(
                "failed to write test lifecycle state {}: {error}",
                self.state_file
            )
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Candidate, ContainerSpec, DEFAULT_IDLE_TTL, LifecycleState, ReclaimReason, generation_name,
        parse_idle_ttl, reclaim_reason, shared_container_slot,
    };
    use crate::suite::CheckoutIdentity;
    use std::time::Duration;

    #[cfg(any(
        feature = "redis",
        feature = "redis-native-tls",
        feature = "postgres",
        feature = "postgres-native-tls",
        feature = "mysql",
        feature = "mysql-native-tls"
    ))]
    fn registry_files(name: &str) -> (std::path::PathBuf, Vec<std::path::PathBuf>) {
        let directory = std::env::temp_dir().join(format!(
            "aster-forge-dedicated-settle-{name}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let files = ["registry.lock", "registry.json"]
            .iter()
            .map(|file| directory.join(file))
            .collect::<Vec<_>>();
        for file in &files {
            std::fs::write(file, b"{}").unwrap();
        }
        (directory, files)
    }

    #[cfg(any(
        feature = "redis",
        feature = "redis-native-tls",
        feature = "postgres",
        feature = "postgres-native-tls",
        feature = "mysql",
        feature = "mysql-native-tls"
    ))]
    fn settle(
        name: &str,
        removal: std::io::Result<std::thread::JoinHandle<Result<(), String>>>,
    ) -> (bool, bool) {
        let (directory, files) = registry_files(name);
        let settled = super::settle_dedicated_removal(name, removal, files.clone());
        let kept = files.iter().all(|file| file.exists());
        std::fs::remove_dir_all(directory).unwrap();
        (settled, kept)
    }

    #[cfg(any(
        feature = "redis",
        feature = "redis-native-tls",
        feature = "postgres",
        feature = "postgres-native-tls",
        feature = "mysql",
        feature = "mysql-native-tls"
    ))]
    #[test]
    fn dedicated_registry_files_go_only_after_a_confirmed_removal() {
        // Removed, or already gone (`remove_container` maps a 404 to Ok).
        let removed = std::thread::spawn(|| Ok(()));
        assert_eq!(settle("removed", Ok(removed)), (true, false));
        let failed = std::thread::spawn(|| Err("daemon refused".to_owned()));
        assert_eq!(settle("failed", Ok(failed)), (false, true));
        let spawn_failed = Err(std::io::Error::other("no threads left"));
        assert_eq!(settle("spawn", spawn_failed), (false, true));
        let panicked = std::thread::spawn(|| -> Result<(), String> { panic!("removal panicked") });
        assert_eq!(settle("panicked", Ok(panicked)), (false, true));
    }

    #[cfg(any(
        feature = "redis",
        feature = "redis-native-tls",
        feature = "postgres",
        feature = "postgres-native-tls",
        feature = "mysql",
        feature = "mysql-native-tls"
    ))]
    #[test]
    fn server_files_match_only_their_own_server() {
        let directory =
            std::env::temp_dir().join(format!("aster-forge-server-files-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        for name in [
            "s-dedicated-1-shard-03.lock",
            "s-dedicated-1-template-ab.json",
            "s-dedicated-10-shard-03.lock",
        ] {
            std::fs::write(directory.join(name), b"").unwrap();
        }
        let mut found = super::files_with_prefix(&directory, "s-dedicated-1-")
            .into_iter()
            .map(|path| path.file_name().unwrap().to_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        found.sort();
        std::fs::remove_dir_all(&directory).unwrap();
        assert_eq!(
            found,
            [
                "s-dedicated-1-shard-03.lock",
                "s-dedicated-1-template-ab.json"
            ]
        );
    }

    #[test]
    fn an_empty_docker_host_is_refused_not_ignored() {
        assert_eq!(super::configured_docker_host(None), None);
        assert_eq!(
            super::configured_docker_host(Some("unix:///run/docker.sock".to_owned())).as_deref(),
            Some("unix:///run/docker.sock")
        );
        let empty = std::panic::catch_unwind(|| super::configured_docker_host(Some(String::new())));
        assert!(empty.is_err());
    }

    #[test]
    fn only_daemons_on_this_machine_are_supported() {
        use super::daemon_shares_loopback;
        for local in [
            "unix:///var/run/docker.sock",
            "npipe:////./pipe/docker_engine",
            "tcp://127.0.0.1:2375",
            "tcp://localhost:2375",
            "http://127.0.0.2:2375",
            "https://[::1]:2376",
        ] {
            assert!(daemon_shares_loopback(local), "{local}");
        }
        for remote in [
            "tcp://docker:2375",
            "tcp://10.0.0.5:2375",
            "https://[2001:db8::1]:2376",
            "ssh://user@host",
            "/var/run/docker.sock",
        ] {
            assert!(!daemon_shares_loopback(remote), "{remote}");
        }
    }

    #[test]
    fn exec_output_keeps_the_real_stdout_tail_past_the_cap() {
        let mut output = super::BoundedExecOutput::new(8, 4);
        output.push_stdout(b"0123");
        output.push_stdout(b"456789abc");
        output.push_stdout(b"de");
        output.push_stderr(b"warn-");
        output.push_stderr(b"fatal");
        assert_eq!(output.stdout, b"01234567", "the result stays capped");
        assert!(output.stdout_truncated);
        assert_eq!(
            output.stdout_tail(),
            "bcde",
            "the tail is the last bytes written"
        );
        assert_eq!(output.stderr_tail(), "atal");
    }

    const NOW: u64 = 1_000_000;
    const TTL: Duration = Duration::from_hours(24);

    fn checkout() -> CheckoutIdentity {
        CheckoutIdentity::for_test("0123456789abcdef", "fedcba9876543210")
    }

    fn candidate(checkout: &str, fingerprint: &str, lifetime: &str, created: u64) -> Candidate {
        Candidate {
            id: "id".to_owned(),
            name: "aster-test-candidate".to_owned(),
            slot: "aster-test-candidate".to_owned(),
            checkout: Some(checkout.to_owned()),
            fingerprint: Some(fingerprint.to_owned()),
            partition: None,
            generation: None,
            lifetime: Some(lifetime.to_owned()),
            owner_pid: None,
            created_unix_secs: Some(created),
        }
    }

    fn state(last_used: u64, pids: &[u32]) -> LifecycleState {
        LifecycleState {
            last_used_unix_secs: last_used,
            last_reclaim_unix_secs: 0,
            pids: pids.to_vec(),
            generation: 0,
        }
    }

    fn decide(candidate: &Candidate, state: Option<&LifecycleState>) -> Option<ReclaimReason> {
        reclaim_reason(
            candidate,
            &checkout(),
            ("current", ""),
            state,
            NOW,
            TTL,
            |pid| pid == 7,
        )
    }

    #[test]
    fn superseded_fingerprint_of_the_same_checkout_is_reclaimed_immediately() {
        let old = candidate("fedcba9876543210", "old", "shared", NOW);
        assert_eq!(
            decide(&old, Some(&state(NOW, &[]))),
            Some(ReclaimReason::SupersededFingerprint)
        );
        // Another checkout's container of an older contract only ages out.
        let sibling = candidate("other", "old", "shared", NOW);
        assert_eq!(decide(&sibling, Some(&state(NOW, &[]))), None);
        // Dedicated containers are never superseded; they belong to their handle.
        let dedicated = candidate("fedcba9876543210", "old", "dedicated", NOW);
        assert_eq!(decide(&dedicated, None), None);
    }

    #[test]
    fn idle_containers_are_reclaimed_by_last_use_or_creation_time() {
        let sibling = candidate("other", "current", "shared", 0);
        let old_use = NOW - TTL.as_secs();
        assert_eq!(
            decide(&sibling, Some(&state(old_use, &[]))),
            Some(ReclaimReason::Idle {
                idle_secs: TTL.as_secs()
            })
        );
        assert_eq!(decide(&sibling, Some(&state(old_use + 1, &[]))), None);

        // Without lifecycle state (for example a wiped temp dir) creation time stands in.
        let created_long_ago = candidate("other", "current", "shared", NOW - 2 * TTL.as_secs());
        assert!(matches!(
            decide(&created_long_ago, None),
            Some(ReclaimReason::Idle { .. })
        ));
        let created_recently = candidate("other", "current", "dedicated", NOW - 10);
        assert_eq!(decide(&created_recently, None), None);
    }

    #[test]
    fn live_registered_processes_protect_any_container() {
        let superseded = candidate("fedcba9876543210", "old", "shared", 0);
        assert_eq!(decide(&superseded, Some(&state(0, &[7]))), None);
        // Dead processes do not.
        assert_eq!(
            decide(&superseded, Some(&state(0, &[8]))),
            Some(ReclaimReason::SupersededFingerprint)
        );
    }

    #[test]
    fn a_live_owner_protects_a_dedicated_container() {
        let mut dedicated = candidate("other", "current", "dedicated", 0);
        dedicated.owner_pid = Some(7);
        assert_eq!(decide(&dedicated, None), None);
        dedicated.owner_pid = Some(8);
        assert!(matches!(
            decide(&dedicated, None),
            Some(ReclaimReason::Idle { .. })
        ));
    }

    #[test]
    fn image_platform_matching_follows_os_architecture_and_variant() {
        use super::image_matches_platform;
        use testcontainers::bollard::models::ImageInspect;
        let image = ImageInspect {
            os: Some("linux".to_owned()),
            architecture: Some("arm64".to_owned()),
            variant: Some("v8".to_owned()),
            ..ImageInspect::default()
        };
        assert!(image_matches_platform(&image, "linux/arm64"));
        assert!(image_matches_platform(&image, "linux/arm64/v8"));
        assert!(!image_matches_platform(&image, "linux/arm64/v7"));
        assert!(!image_matches_platform(&image, "linux/amd64"));
    }

    #[test]
    fn reserved_host_ports_are_distinct_within_one_request() {
        let spec = ContainerSpec {
            ports: vec![1025, 8025, 1110, 6379],
            ..redis_like_spec()
        };
        for _ in 0..50 {
            let ports = super::reserve_host_ports(&spec);
            let mut hosts = ports.0.iter().map(|(_, host)| *host).collect::<Vec<_>>();
            hosts.sort_unstable();
            hosts.dedup();
            assert_eq!(hosts.len(), spec.ports.len());
        }
    }

    fn redis_like_spec() -> ContainerSpec {
        ContainerSpec {
            backend: "redis",
            image: "redis",
            tag: "7-alpine",
            ports: vec![6379],
            env: Vec::new(),
            cmd: Vec::new(),
            shm_size: None,
            partition: None,
        }
    }

    #[test]
    fn idle_ttl_defaults_to_a_day_and_accepts_seconds() {
        assert_eq!(parse_idle_ttl(None), DEFAULT_IDLE_TTL);
        assert_eq!(parse_idle_ttl(Some(" ")), DEFAULT_IDLE_TTL);
        assert_eq!(parse_idle_ttl(Some("3600")), Duration::from_hours(1));
        assert_eq!(parse_idle_ttl(Some("0")), Duration::ZERO);
        assert!(std::panic::catch_unwind(|| parse_idle_ttl(Some("1d"))).is_err());
    }

    #[test]
    fn fingerprint_and_name_follow_the_container_contract() {
        let base = ContainerSpec {
            backend: "redis",
            image: "redis",
            tag: "7-alpine",
            ports: vec![6379],
            env: Vec::new(),
            cmd: Vec::new(),
            shm_size: None,
            partition: None,
        };
        let changed = ContainerSpec {
            cmd: vec!["redis-server".to_owned(), "--save".to_owned()],
            ..base.clone()
        };
        assert_ne!(base.fingerprint(), changed.fingerprint());
        assert_eq!(base.fingerprint(), base.clone().fingerprint());

        let name = shared_container_slot(&checkout(), &base);
        assert_eq!(
            name,
            format!(
                "aster-test-forge-lifecycle-test-fedcba987654-redis-{}-{}",
                &base.fingerprint()[..12],
                &super::state_dir_id()[..8]
            )
        );
        assert_eq!(generation_name(&name, 0), name);
        assert_eq!(generation_name(&name, 2), format!("{name}-g2"));

        // A partition selects its own container without changing the contract.
        let partitioned = ContainerSpec {
            partition: Some("suite-a".to_owned()),
            ..base.clone()
        };
        assert_eq!(partitioned.fingerprint(), base.fingerprint());
        assert_eq!(
            shared_container_slot(&checkout(), &partitioned),
            format!(
                "aster-test-forge-lifecycle-test-fedcba987654-redis-suite-a-{}-{}",
                &base.fingerprint()[..12],
                &super::state_dir_id()[..8]
            )
        );
    }

    #[test]
    fn lifecycle_state_registers_processes_once() {
        let mut state = LifecycleState::default();
        state.register(std::process::id(), 10);
        state.register(std::process::id(), 20);
        assert_eq!(state.pids, vec![std::process::id()]);
        assert_eq!(state.last_used_unix_secs, 20);
        assert_eq!(state.live_processes(), vec![std::process::id()]);
        state.pids.push(u32::MAX);
        state.prune_dead_processes();
        assert_eq!(state.pids, vec![std::process::id()]);
    }
}

/// Docker-backed lifecycle tests.
///
/// Every test uses a random repository and checkout id, so the label-scoped scans and the
/// cleanup guard can only ever see containers the test created itself.
#[cfg(all(test, any(feature = "redis", feature = "redis-native-tls")))]
mod docker_tests {
    use super::{
        ContainerSpec, LABEL_BACKEND, LABEL_CHECKOUT, LABEL_FINGERPRINT, LABEL_LIFETIME,
        LABEL_MANAGED, LABEL_OWNER_UID, LABEL_REPOSITORY, LifecycleLock, LifecycleState,
        docker_client, ensure_shared_with, generation_name, owner_uid, shared_container_slot,
        unix_now,
    };
    use crate::redis::RedisTestContainer;
    use crate::suite::{CheckoutIdentity, TestContainerSuite};
    use std::collections::HashMap;
    use std::sync::Arc;
    use testcontainers::bollard::models::ContainerCreateBody;
    use testcontainers::bollard::query_parameters::{
        CreateContainerOptionsBuilder, ListContainersOptionsBuilder, StopContainerOptionsBuilder,
    };
    use testcontainers::{GenericImage, runners::AsyncRunner};

    #[tokio::test]
    async fn removing_an_already_gone_container_counts_as_removed() {
        // A name no container can have: the daemon answers 404, which is success.
        let missing = format!("aster-forge-test-never-created-{}", unique_id());
        super::remove_container(&docker_client(), &missing)
            .await
            .expect("a missing container is already removed");
    }

    /// Random-looking id unique across processes and across parallel tests of one process.
    ///
    /// The counter matters: the system clock can have microsecond resolution, so two test
    /// threads could otherwise read the same time and share an id, and with it a slot.
    fn unique_id() -> String {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        crate::suite::stable_hash(format!("{nanos}-{}-{sequence}", std::process::id()).as_bytes())
    }

    /// Removes every container labeled with the guarded repositories and exactly the lifecycle
    /// and suite state files the test registered, even when the test fails.
    struct RepositoryCleanup {
        repositories: Vec<String>,
        files: Vec<std::path::PathBuf>,
    }

    impl RepositoryCleanup {
        fn new(repositories: &[&str]) -> Self {
            Self {
                repositories: repositories.iter().map(|id| (*id).to_owned()).collect(),
                files: Vec::new(),
            }
        }

        /// Tracks the lifecycle lock and state of a slot or planted container name.
        fn lifecycle(&mut self, name: &str) {
            let directory = &super::lifecycle_directory().path;
            self.files.push(directory.join(format!("{name}.lock")));
            self.files.push(directory.join(format!("{name}.json")));
        }

        /// Tracks the suite registry files of one service.
        fn suite(&mut self, suite: &TestContainerSuite, service: &str) {
            self.files.push(suite.lock_path(service));
            self.files.push(suite.state_path(service));
        }
    }

    impl Drop for RepositoryCleanup {
        // Best effort: a failing test may already be unwinding, so nothing here may panic.
        fn drop(&mut self) {
            let repositories = self.repositories.clone();
            let cleanup = std::thread::Builder::new().spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                runtime.block_on(async {
                    for repository in repositories {
                        for id in containers_of(&repository).await {
                            if let Err(error) = super::remove_container(&docker_client(), &id).await
                            {
                                tracing::warn!(%error, "failed to remove lifecycle test container");
                            }
                        }
                    }
                });
            });
            match cleanup {
                Ok(cleanup) => {
                    if cleanup.join().is_err() {
                        tracing::warn!("lifecycle test cleanup thread panicked");
                    }
                }
                Err(error) => tracing::warn!(%error, "failed to spawn lifecycle test cleanup"),
            }
            // Only files this test registered: never a pattern that could match the lock of
            // another test or a real checkout.
            for file in &self.files {
                let _ = std::fs::remove_file(file);
            }
        }
    }

    async fn containers_of(repository: &str) -> Vec<String> {
        let filters = HashMap::from([("label", vec![format!("{LABEL_REPOSITORY}={repository}")])]);
        docker_client()
            .list_containers(Some(
                ListContainersOptionsBuilder::new()
                    .all(true)
                    .filters(&filters)
                    .build(),
            ))
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|summary| summary.id)
            .collect()
    }

    /// Returns the id under `name`, `None` only when Docker reports it missing.
    async fn container_id(name: &str) -> Option<String> {
        match docker_client().inspect_container(name, None).await {
            Ok(inspected) => inspected.id,
            Err(error) if super::is_not_found(&error) => None,
            Err(error) => panic!("failed to inspect {name}: {error}"),
        }
    }

    /// Creates a labeled container from the Redis image without publishing any port.
    async fn plant(name: &str, labels: &[(&str, String)], started: bool) -> String {
        let docker = docker_client();
        // Pull only when missing, like the production create path: a registry hiccup must not
        // fail a test whose image is already local.
        if docker.inspect_image("redis:7-alpine").await.is_err() {
            drop(
                GenericImage::new("redis", "7-alpine")
                    .pull_image()
                    .await
                    .expect("Redis image should be available"),
            );
        }
        let labels = labels
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect();
        let id = docker
            .create_container(
                Some(CreateContainerOptionsBuilder::new().name(name).build()),
                ContainerCreateBody {
                    image: Some("redis:7-alpine".to_owned()),
                    labels: Some(labels),
                    ..Default::default()
                },
            )
            .await
            .expect("planted container should be created")
            .id;
        if started {
            docker
                .start_container(&id, None)
                .await
                .expect("planted container should start");
        }
        id
    }

    async fn assert_redis_answers(container: &RedisTestContainer) {
        let client = redis::Client::open(container.url()).unwrap();
        let mut connection = client.get_multiplexed_async_connection().await.unwrap();
        let response: String = redis::cmd("PING")
            .query_async(&mut connection)
            .await
            .unwrap();
        assert_eq!(response, "PONG");
    }

    fn redis_spec() -> ContainerSpec {
        crate::redis::shared_redis_spec()
    }

    #[tokio::test]
    async fn stopped_shared_container_is_restarted_in_place_under_users() {
        let repository = unique_id();
        let mut cleanup = RepositoryCleanup::new(&[&repository]);
        let checkout = Arc::new(CheckoutIdentity::for_test(&repository, &unique_id()));
        let suite = TestContainerSuite::with_checkout("forge-lifecycle-stopped", checkout.clone());
        let name = shared_container_slot(&checkout, &redis_spec());
        cleanup.lifecycle(&name);
        cleanup.suite(&suite, "redis");
        let stop = || async {
            docker_client()
                .stop_container(&name, Some(StopContainerOptionsBuilder::new().t(0).build()))
                .await
                .unwrap();
        };

        let first = RedisTestContainer::start(&suite).await;
        assert_redis_answers(&first).await;
        let first_id = container_id(&name).await.expect("shared container exists");

        // This process is a registered user, so the stopped container is restarted in place.
        stop().await;
        let restarted = RedisTestContainer::start(&suite).await;
        assert_redis_answers(&restarted).await;
        assert_eq!(container_id(&name).await, Some(first_id.clone()));

        // A healthy container is reused as is.
        let reused = RedisTestContainer::start(&suite).await;
        assert_eq!(reused.url(), restarted.url());
        assert_eq!(container_id(&name).await, Some(first_id));
    }

    #[tokio::test]
    async fn stopped_container_whose_users_exited_is_recreated() {
        let repository = unique_id();
        let mut cleanup = RepositoryCleanup::new(&[&repository]);
        let checkout = Arc::new(CheckoutIdentity::for_test(&repository, &unique_id()));
        let slot = shared_container_slot(&checkout, &redis_spec());
        cleanup.lifecycle(&slot);
        // A stopped container whose only registered user is a process that really exited: the
        // normal PID pruning, not a reset, frees it for recreation.
        let stale = plant(&slot, &owned_labels(&repository, &slot, 0), false).await;
        let mut child = std::process::Command::new(if cfg!(windows) { "cmd" } else { "sh" })
            .args(if cfg!(windows) {
                ["/C", "exit 0"]
            } else {
                ["-c", "exit 0"]
            })
            .spawn()
            .expect("short-lived child should spawn");
        let exited = child.id();
        child.wait().expect("child should exit");
        LifecycleLock::try_acquire(&slot)
            .unwrap()
            .expect("slot lock should be free")
            .save(&LifecycleState {
                pids: vec![exited],
                last_used_unix_secs: unix_now(),
                ..LifecycleState::default()
            });

        let suite = TestContainerSuite::with_checkout("forge-lifecycle-exited", checkout);
        cleanup.suite(&suite, "redis");
        let container = RedisTestContainer::start(&suite).await;
        assert_redis_answers(&container).await;
        let replacement = container_id(&slot).await.expect("shared container exists");
        assert_ne!(
            stale, replacement,
            "an unused stopped container is recreated"
        );
    }

    #[tokio::test]
    async fn shared_container_without_port_mapping_is_recreated() {
        let repository = unique_id();
        let mut cleanup = RepositoryCleanup::new(&[&repository]);
        let checkout = Arc::new(CheckoutIdentity::for_test(&repository, &unique_id()));
        let suite = TestContainerSuite::with_checkout("forge-lifecycle-no-port", checkout.clone());
        let spec = redis_spec();
        let name = shared_container_slot(&checkout, &spec);
        cleanup.lifecycle(&name);
        cleanup.suite(&suite, "redis");
        // Reproduces the PortNotExposed failure: a running container under the shared name
        // with every label but no published port.
        let broken = plant(
            &name,
            &[
                (LABEL_MANAGED, "true".to_owned()),
                (LABEL_REPOSITORY, repository.clone()),
                (LABEL_CHECKOUT, checkout.checkout().to_owned()),
                (LABEL_BACKEND, "redis".to_owned()),
                (LABEL_FINGERPRINT, spec.fingerprint()),
                (LABEL_LIFETIME, "shared".to_owned()),
                (LABEL_OWNER_UID, owner_uid()),
                (super::LABEL_STATE_DIR, super::state_dir_id()),
            ],
            true,
        )
        .await;

        let container = RedisTestContainer::start(&suite).await;
        assert_redis_answers(&container).await;
        let replacement = container_id(&name).await.expect("shared container exists");
        assert_ne!(
            broken, replacement,
            "the unmapped container must be replaced"
        );
    }

    #[tokio::test]
    async fn foreign_container_under_the_shared_name_is_neither_reused_nor_removed() {
        let repository = unique_id();
        let mut cleanup = RepositoryCleanup::new(&[&repository]);
        let checkout = Arc::new(CheckoutIdentity::for_test(&repository, &unique_id()));
        let name = shared_container_slot(&checkout, &redis_spec());
        // Carries the repository label only so the cleanup guard can find it.
        let foreign = plant(&name, &[(LABEL_REPOSITORY, repository.clone())], false).await;

        let suite = TestContainerSuite::with_checkout("forge-lifecycle-foreign", checkout);
        cleanup.lifecycle(&name);
        cleanup.suite(&suite, "redis");
        let start = tokio::spawn(async move {
            RedisTestContainer::start(&suite).await;
        });
        assert!(start.await.is_err_and(|error| error.is_panic()));
        assert_eq!(container_id(&name).await, Some(foreign));
    }

    fn owned_labels(repository: &str, slot: &str, generation: u32) -> Vec<(&'static str, String)> {
        vec![
            (super::LABEL_GENERATION, generation.to_string()),
            (LABEL_MANAGED, "true".to_owned()),
            (LABEL_REPOSITORY, repository.to_owned()),
            (LABEL_BACKEND, "redis".to_owned()),
            (LABEL_OWNER_UID, owner_uid()),
            (super::LABEL_STATE_DIR, super::state_dir_id()),
            (LABEL_LIFETIME, "shared".to_owned()),
            (super::LABEL_SLOT, slot.to_owned()),
        ]
    }

    #[tokio::test]
    async fn reclaim_keeps_a_same_name_replacement_and_its_state() {
        let repository = unique_id();
        let mut cleanup = RepositoryCleanup::new(&[&repository]);
        let name = format!("aster-test-lifecycle-{}-replaced", &repository[..8]);
        cleanup.lifecycle(&name);
        // The scan listed instance A (now gone); instance B took over the name and registered.
        let replacement = plant(&name, &owned_labels(&repository, &name, 0), false).await;
        let recorded = LifecycleState {
            last_used_unix_secs: unix_now(),
            ..LifecycleState::default()
        };
        LifecycleLock::try_acquire(&name)
            .unwrap()
            .expect("slot lock should be free")
            .save(&recorded);
        let listed = super::Candidate {
            id: "0".repeat(64),
            name: name.clone(),
            slot: name.clone(),
            checkout: None,
            fingerprint: None,
            partition: None,
            generation: Some(0),
            lifetime: Some("shared".to_owned()),
            owner_pid: None,
            created_unix_secs: Some(0),
        };

        super::reclaim_shared_candidate(&docker_client(), &listed, &|_, _| {
            Some(super::ReclaimReason::SupersededFingerprint)
        })
        .await;

        assert_eq!(container_id(&name).await, Some(replacement));
        let lock = LifecycleLock::try_acquire(&name)
            .unwrap()
            .expect("slot lock should be free");
        assert!(
            matches!(lock.load(), super::LoadedState::Present(state) if state == recorded),
            "the replacement's state must be preserved"
        );
    }

    #[tokio::test]
    async fn abandoned_generation_of_the_own_slot_is_reclaimed() {
        let repository = unique_id();
        let mut cleanup = RepositoryCleanup::new(&[&repository]);
        let checkout = Arc::new(CheckoutIdentity::for_test(&repository, &unique_id()));
        let slot = shared_container_slot(&checkout, &redis_spec());
        cleanup.lifecycle(&slot);
        // Generation 0 failed to create and its cleanup failed too; generation 1 is current.
        plant(&slot, &owned_labels(&repository, &slot, 0), false).await;
        // A generation newer than the recorded one means the state may be stale: kept.
        let newer = generation_name(&slot, 2);
        plant(&newer, &owned_labels(&repository, &slot, 2), false).await;
        LifecycleLock::try_acquire(&slot)
            .unwrap()
            .expect("slot lock should be free")
            .save(&LifecycleState {
                generation: 1,
                ..LifecycleState::default()
            });

        let suite = TestContainerSuite::with_checkout("forge-lifecycle-abandoned", checkout);
        cleanup.suite(&suite, "redis");
        let container = RedisTestContainer::start(&suite).await;
        assert_redis_answers(&container).await;
        assert_eq!(
            container_id(&slot).await,
            None,
            "abandoned generation is removed"
        );
        assert!(container_id(&generation_name(&slot, 1)).await.is_some());
        assert!(
            container_id(&newer).await.is_some(),
            "a newer generation is never treated as abandoned"
        );
    }

    #[tokio::test]
    async fn failed_create_cleans_up_and_moves_to_a_new_generation() {
        let repository = unique_id();
        let mut cleanup = RepositoryCleanup::new(&[&repository]);
        let checkout = Arc::new(CheckoutIdentity::for_test(&repository, &unique_id()));
        let spec = redis_spec();
        let slot = shared_container_slot(&checkout, &spec);
        cleanup.lifecycle(&slot);
        let attempts = std::sync::Mutex::new(Vec::new());
        // A real half-created container carries the request's ownership and slot labels.
        let planted_labels = owned_labels(&repository, &slot, 0);

        // Simulates Docker creating the container but failing to attach its network endpoint
        // (an orphan endpoint with the same name): the container stays in `Created` and every
        // retry under that name fails.
        let ports = ensure_shared_with(
            &checkout,
            &spec,
            crate::redis::probe_redis_ports,
            super::DEFAULT_IDLE_TTL,
            |request| {
                let name = request.name.clone();
                let first = {
                    let mut attempts = attempts.lock().unwrap();
                    attempts.push(name.clone());
                    attempts.len() == 1
                };
                let planted_labels = planted_labels.clone();
                async move {
                    if first {
                        plant(&name, &planted_labels, false).await;
                        Err(format!(
                            "endpoint with name {name} already exists in network bridge"
                        ))
                    } else {
                        super::create_container(&docker_client(), &request).await
                    }
                }
            },
        )
        .await;

        let attempts = attempts.into_inner().unwrap();
        assert_eq!(attempts, vec![slot.clone(), generation_name(&slot, 1)]);
        assert_eq!(
            container_id(&slot).await,
            None,
            "half-created container is removed"
        );
        let created = container_id(&generation_name(&slot, 1))
            .await
            .expect("the next generation is created");

        // Every later start agrees on the recorded generation and reuses it.
        let suite =
            TestContainerSuite::with_checkout("forge-lifecycle-generation", checkout.clone());
        cleanup.suite(&suite, "redis");
        let reused = RedisTestContainer::start(&suite).await;
        assert_eq!(
            reused.url(),
            format!("redis://127.0.0.1:{}/0", ports.ports.host_port(6379))
        );
        assert_eq!(
            container_id(&generation_name(&slot, 1)).await,
            Some(created)
        );
        assert_eq!(container_id(&slot).await, None);
    }

    #[tokio::test]
    async fn startup_reclaims_superseded_and_idle_containers_but_keeps_used_ones() {
        let repository = unique_id();
        let foreign_repository = unique_id();
        let mut cleanup = RepositoryCleanup::new(&[&repository, &foreign_repository]);
        let checkout_id = unique_id();
        let sibling_checkout = unique_id();
        let checkout = Arc::new(CheckoutIdentity::for_test(&repository, &checkout_id));
        let uid = owner_uid();
        let fingerprint = redis_spec().fingerprint();
        let labels = |repository: &str, checkout: &str, fingerprint: &str| {
            vec![
                (LABEL_MANAGED, "true".to_owned()),
                (LABEL_REPOSITORY, repository.to_owned()),
                (LABEL_CHECKOUT, checkout.to_owned()),
                (LABEL_BACKEND, "redis".to_owned()),
                (LABEL_FINGERPRINT, fingerprint.to_owned()),
                (LABEL_LIFETIME, "shared".to_owned()),
                (LABEL_OWNER_UID, uid.clone()),
                (super::LABEL_STATE_DIR, super::state_dir_id()),
            ]
        };
        let prefix = format!("aster-test-lifecycle-{}", &repository[..8]);
        let superseded = format!("{prefix}-superseded");
        let idle = format!("{prefix}-idle");
        let in_use = format!("{prefix}-in-use");
        let locked = format!("{prefix}-locked");
        let other_repository = format!("{prefix}-foreign");
        for name in [&superseded, &idle, &in_use, &locked, &other_repository] {
            cleanup.lifecycle(name);
        }
        cleanup.lifecycle(&shared_container_slot(&checkout, &redis_spec()));
        let sibling = labels(&repository, &sibling_checkout, &fingerprint);
        plant(
            &superseded,
            &labels(&repository, &checkout_id, "0000000000000000"),
            false,
        )
        .await;
        plant(&idle, &sibling, false).await;
        plant(&in_use, &sibling, false).await;
        plant(&locked, &sibling, false).await;
        plant(
            &other_repository,
            &labels(&foreign_repository, &sibling_checkout, &fingerprint),
            false,
        )
        .await;

        let long_ago = unix_now() - 2 * 24 * 60 * 60;
        let write_state = |name: &str, pids: &[u32]| {
            LifecycleLock::try_acquire(name)
                .unwrap()
                .expect("planted state lock should be free")
                .save(&LifecycleState {
                    last_used_unix_secs: long_ago,
                    last_reclaim_unix_secs: 0,
                    pids: pids.to_vec(),
                    generation: 0,
                });
        };
        write_state(&idle, &[]);
        write_state(&in_use, &[std::process::id()]);
        write_state(&locked, &[]);
        write_state(&other_repository, &[]);
        // Simulates another process starting this container right now.
        let held = LifecycleLock::try_acquire(&locked)
            .unwrap()
            .expect("lock should be free");

        // Inject the default threshold: a developer's ASTER_TEST_CONTAINER_IDLE_TTL_SECS must not
        // change what this test expects.
        let ports = ensure_shared_with(
            &checkout,
            &redis_spec(),
            crate::redis::probe_redis_ports,
            super::DEFAULT_IDLE_TTL,
            |request| async move { super::create_container(&docker_client(), &request).await },
        )
        .await;
        assert!(crate::redis::probe_redis_ports(ports.ports).await);
        drop(held);

        assert_eq!(
            container_id(&superseded).await,
            None,
            "superseded fingerprint"
        );
        assert_eq!(container_id(&idle).await, None, "idle sibling checkout");
        assert!(
            container_id(&in_use).await.is_some(),
            "live process protects"
        );
        assert!(container_id(&locked).await.is_some(), "held lock protects");
        assert!(
            container_id(&other_repository).await.is_some(),
            "reclamation is scoped to the repository"
        );
    }
}
