//! Shared container state: lock files, per-process resource registry, and stale-process pruning.
//!
//! Test binaries from several processes may share one reusable container. The state file records
//! which process created which resources (per-test databases and users, [`TestResource`]), so a
//! later process can clean up resources whose owner process already exited. `PostgreSQL` and `MySQL`
//! reclaim the exited processes of the current nextest run too (`MySQL` off the test's path, #484);
//! Redis and Mailpit leave the current run's entries to a later run.

#![expect(
    clippy::panic,
    reason = "test support: a broken test environment panics with a message (crate docs)"
)]
// Only the Unix private-directory paths (and the Unix-only security tests) unwrap a lock or state
// file's name; the other platforms' paths don't, so the expectation is Unix's.
#![cfg_attr(
    unix,
    expect(
        clippy::unwrap_used,
        reason = "test support: a broken test environment panics with a message (crate docs)"
    )
)]

use crate::suite::TestContainerSuite;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
#[cfg(not(unix))]
use std::fs::OpenOptions;
#[cfg(not(unix))]
use std::io::{Read, Write};

/// One resource a test process created in a shared container, dropped by a later run when the
/// process exited without dropping it.
///
/// The variant order is the cleanup order: a database goes before a user, so a `PostgreSQL` role
/// no longer has a database that depends on it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TestResource {
    /// A database (a `MySQL` schema).
    Database(String),
    /// A login: a `MySQL` user (`'name'@'%'`) or a `PostgreSQL` role.
    User(String),
}

impl TestResource {
    /// Returns the database or user name.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Database(name) | Self::User(name) => name,
        }
    }
}

/// Serializable registry of test processes and the resources they created.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(from = "StateFile", into = "StateFile")]
pub struct SharedContainerState {
    pids: Vec<u32>,
    resources_by_pid: BTreeMap<u32, Vec<TestResource>>,
    execution_id_by_pid: BTreeMap<u32, String>,
    shared_resources: Vec<String>,
    endpoint: Option<SharedContainerEndpoint>,
}

/// The state file's shape.
///
/// Databases keep the field and the bare-name form of the files written before users were
/// registered: such a file reads as databases only. Checkouts of one suite share the file, and an
/// older `aster_forge_test` still reads this one: it ignores `users_by_pid`, so the only loss is a
/// user whose entry it rewrites away, which stays in the container as it did before.
#[derive(Default, Deserialize, Serialize)]
struct StateFile {
    #[serde(default)]
    pids: Vec<u32>,
    #[serde(default)]
    resources_by_pid: BTreeMap<u32, Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    users_by_pid: BTreeMap<u32, Vec<String>>,
    #[serde(default)]
    execution_id_by_pid: BTreeMap<u32, String>,
    #[serde(default)]
    shared_resources: Vec<String>,
    #[serde(default)]
    endpoint: Option<SharedContainerEndpoint>,
}

impl From<StateFile> for SharedContainerState {
    fn from(file: StateFile) -> Self {
        let mut resources_by_pid = BTreeMap::<u32, Vec<TestResource>>::new();
        for (pid, names) in file.resources_by_pid {
            resources_by_pid
                .entry(pid)
                .or_default()
                .extend(names.into_iter().map(TestResource::Database));
        }
        for (pid, names) in file.users_by_pid {
            resources_by_pid
                .entry(pid)
                .or_default()
                .extend(names.into_iter().map(TestResource::User));
        }
        Self {
            pids: file.pids,
            resources_by_pid,
            execution_id_by_pid: file.execution_id_by_pid,
            shared_resources: file.shared_resources,
            endpoint: file.endpoint,
        }
    }
}

impl From<SharedContainerState> for StateFile {
    fn from(state: SharedContainerState) -> Self {
        let mut resources_by_pid = BTreeMap::<u32, Vec<String>>::new();
        let mut users_by_pid = BTreeMap::<u32, Vec<String>>::new();
        for (pid, resources) in state.resources_by_pid {
            for resource in resources {
                let (by_pid, name) = match resource {
                    TestResource::Database(name) => (&mut resources_by_pid, name),
                    TestResource::User(name) => (&mut users_by_pid, name),
                };
                by_pid.entry(pid).or_default().push(name);
            }
        }
        Self {
            pids: state.pids,
            resources_by_pid,
            users_by_pid,
            execution_id_by_pid: state.execution_id_by_pid,
            shared_resources: state.shared_resources,
            endpoint: state.endpoint,
        }
    }
}

/// Last verified endpoint of one reusable suite container.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct SharedContainerEndpoint {
    identity: String,
    port: u16,
}

impl SharedContainerEndpoint {
    /// Creates endpoint state for a concrete image/container contract.
    ///
    /// # Panics
    ///
    /// Panics when identity is empty or multiline, or when port is zero.
    #[must_use]
    pub fn new(identity: impl Into<String>, port: u16) -> Self {
        let identity = identity.into();
        assert!(
            !identity.is_empty() && !identity.contains(['\r', '\n']),
            "shared container endpoint identity must be a non-empty single-line value"
        );
        assert_ne!(port, 0, "shared container endpoint port must be non-zero");
        Self { identity, port }
    }

    /// Returns whether this endpoint belongs to the requested container contract.
    #[must_use]
    pub fn matches(&self, identity: &str) -> bool {
        self.identity == identity
    }

    /// Returns the published host port.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
    }
}

impl SharedContainerState {
    /// Registers a live process id.
    pub fn register_pid(&mut self, pid: u32) {
        self.register_pid_for_execution(pid, None);
    }

    /// Registers the current test process and its nextest run, when present.
    pub fn register_current_process(&mut self) {
        let execution_id = current_execution_id();
        self.register_pid_for_execution(std::process::id(), execution_id.as_deref());
    }

    fn register_pid_for_execution(&mut self, pid: u32, execution_id: Option<&str>) {
        if !self.pids.contains(&pid) {
            self.pids.push(pid);
        }
        if let Some(execution_id) = execution_id {
            self.execution_id_by_pid
                .insert(pid, execution_id.to_string());
        } else {
            self.execution_id_by_pid.remove(&pid);
        }
        self.normalize();
    }

    /// Records a resource (for example a per-test database) owned by `pid`.
    pub fn remember_resource(&mut self, pid: u32, resource: &TestResource) {
        self.register_pid(pid);
        self.remember_registered_resource(pid, resource);
    }

    /// Records a resource owned by the current test process and nextest run.
    pub fn remember_current_process_resource(&mut self, resource: &TestResource) {
        self.register_current_process();
        self.remember_registered_resource(std::process::id(), resource);
    }

    fn remember_registered_resource(&mut self, pid: u32, resource: &TestResource) {
        let resources = self.resources_by_pid.entry(pid).or_default();
        if !resources.contains(resource) {
            resources.push(resource.clone());
        }
        resources.sort_unstable();
    }

    /// Removes one resource from `pid` after the owning test cleaned it up successfully.
    pub fn forget_resource(&mut self, pid: u32, resource: &TestResource) {
        let remove_owner = if let Some(resources) = self.resources_by_pid.get_mut(&pid) {
            resources.retain(|registered| registered != resource);
            resources.is_empty()
        } else {
            false
        };
        if remove_owner {
            self.resources_by_pid.remove(&pid);
        }
        self.normalize();
    }

    /// Records a suite-scoped resource that must survive the producer process.
    ///
    /// Products use this for durable test fixtures such as a migrated template database. Unlike
    /// per-process resources, these entries are never returned by [`Self::prune_stale`]; the
    /// product owns fingerprint-based invalidation and explicit cleanup.
    pub fn remember_shared_resource(&mut self, resource: &str) {
        if !self.shared_resources.iter().any(|name| name == resource) {
            self.shared_resources.push(resource.to_string());
        }
        self.normalize();
    }

    /// Removes a suite-scoped resource after explicit product cleanup.
    pub fn forget_shared_resource(&mut self, resource: &str) {
        self.shared_resources.retain(|name| name != resource);
        self.normalize();
    }

    /// Returns suite-scoped resources retained independently of a producer PID.
    #[must_use]
    pub fn shared_resources(&self) -> &[String] {
        &self.shared_resources
    }

    /// Returns the last verified reusable-container endpoint.
    #[must_use]
    pub fn endpoint(&self) -> Option<&SharedContainerEndpoint> {
        self.endpoint.as_ref()
    }

    /// Publishes the last verified reusable-container endpoint.
    pub fn set_endpoint(&mut self, endpoint: SharedContainerEndpoint) {
        self.endpoint = Some(endpoint);
    }

    /// Clears an endpoint that no longer accepts a readiness probe.
    pub fn clear_endpoint(&mut self) {
        self.endpoint = None;
    }

    /// Returns resources attributed to registered processes.
    ///
    /// This can include resources from processes that exited during the current nextest run.
    #[must_use]
    pub fn live_resources(&self) -> Vec<&TestResource> {
        self.resources_by_pid.values().flatten().collect()
    }

    /// Removes entries whose process no longer exists and returns the orphaned resources.
    pub fn prune_stale(&mut self) -> Vec<TestResource> {
        self.prune_stale_for_execution(std::process::id(), None, DeadInCurrentRun::Reclaim)
    }

    /// Prunes resources from previous executions while retaining dead processes from this
    /// nextest run until the run finishes.
    ///
    /// Deferring same-run cleanup avoids interleaving large schema drops with schema creation in
    /// process-per-test database suites. A later run has a different `NEXTEST_RUN_ID` and reclaims
    /// the retained resources deterministically.
    pub fn prune_stale_before_current_execution(&mut self) -> Vec<TestResource> {
        let execution_id = current_execution_id();
        self.prune_stale_for_execution(
            std::process::id(),
            execution_id.as_deref(),
            DeadInCurrentRun::Retain,
        )
    }

    /// Removes resources owned by exited processes, including processes from this nextest run.
    ///
    /// `PostgreSQL` and `MySQL` use this rolling policy because retaining every isolated database
    /// until the next run can exhaust ephemeral CI disks (`MySQL` drops them off the test's path,
    /// #484). Live processes and suite-scoped resources remain registered, so concurrent tests and
    /// reusable templates are not disturbed.
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    pub(crate) fn prune_stale_during_current_execution(&mut self) -> Vec<TestResource> {
        let execution_id = current_execution_id();
        self.prune_stale_for_execution(
            std::process::id(),
            execution_id.as_deref(),
            DeadInCurrentRun::Reclaim,
        )
    }

    fn prune_stale_for_execution(
        &mut self,
        current_pid: u32,
        current_execution_id: Option<&str>,
        dead_in_current_run: DeadInCurrentRun,
    ) -> Vec<TestResource> {
        let stale_pids = self
            .pids
            .iter()
            .copied()
            .filter(|pid| {
                let recorded_execution_id = self.execution_id_by_pid.get(pid).map(String::as_str);
                let reused_by_current_process =
                    *pid == current_pid && recorded_execution_id != current_execution_id;
                let is_running = process_is_running(*pid);
                let deferred_from_current_execution = dead_in_current_run
                    == DeadInCurrentRun::Retain
                    && !is_running
                    && current_execution_id.is_some()
                    && recorded_execution_id == current_execution_id;

                reused_by_current_process || (!is_running && !deferred_from_current_execution)
            })
            .collect::<Vec<_>>();
        let orphaned = stale_pids
            .iter()
            .flat_map(|pid| self.resources_by_pid.remove(pid).unwrap_or_default())
            .collect::<Vec<_>>();

        self.pids.retain(|pid| !stale_pids.contains(pid));
        self.normalize();
        orphaned
    }

    fn normalize(&mut self) {
        self.pids.sort_unstable();
        self.pids.dedup();
        self.resources_by_pid
            .retain(|pid, _| self.pids.binary_search(pid).is_ok());
        self.execution_id_by_pid
            .retain(|pid, _| self.pids.binary_search(pid).is_ok());
        for resources in self.resources_by_pid.values_mut() {
            resources.sort_unstable();
            resources.dedup();
        }
        self.shared_resources.sort_unstable();
        self.shared_resources.dedup();
    }
}

/// What a prune does with the resources of processes that exited during the current nextest run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeadInCurrentRun {
    /// Keep them until a later run reclaims them.
    Retain,
    /// Reclaim them now, like those of any exited process.
    Reclaim,
}

/// Exclusive filesystem lock guarding one service's state file.
///
/// Hold the lock for the whole read-modify-write cycle. The lock is released when the guard
/// drops.
pub struct ContainerStateLock {
    _file: File,
    #[cfg(unix)]
    directory: std::sync::Arc<aster_forge_utils::state_directory::StateDirectory>,
    state_path: std::path::PathBuf,
}

impl ContainerStateLock {
    /// Acquires the exclusive lock for `service` within `suite`, blocking until available.
    ///
    /// # Panics
    ///
    /// Panics when the lock file cannot be opened or exclusively locked.
    #[must_use]
    pub fn acquire(suite: &TestContainerSuite, service: &str) -> Self {
        let lock_path = suite.lock_path(service);
        #[cfg(unix)]
        let file = suite
            .directory
            .open_lock(
                lock_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap(),
            )
            .unwrap_or_else(|error| panic!("unsafe test lock {}: {error}", lock_path.display()));
        #[cfg(not(unix))]
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap_or_else(|error| {
                panic!(
                    "failed to open test container lock {}: {error}",
                    lock_path.display()
                )
            });
        file.lock_exclusive().unwrap_or_else(|error| {
            panic!(
                "failed to lock test container state {}: {error}",
                lock_path.display()
            )
        });
        Self {
            _file: file,
            #[cfg(unix)]
            directory: suite.directory.clone(),
            state_path: suite.state_path(service),
        }
    }

    /// Loads the state file, tolerating a missing or empty file.
    ///
    /// # Panics
    ///
    /// Panics when the state file cannot be read or contains invalid JSON.
    #[must_use]
    pub fn load(&self) -> SharedContainerState {
        #[cfg(unix)]
        let raw = {
            let directory = &self.directory;
            let bytes = match directory.read(
                self.state_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap(),
                16 * 1024 * 1024,
            ) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return SharedContainerState::default();
                }
                Err(error) => panic!("unsafe test state read: {error}"),
            };
            String::from_utf8(bytes).unwrap()
        };
        #[cfg(not(unix))]
        let raw = {
            if !self.state_path.exists() {
                return SharedContainerState::default();
            }

            let mut raw = String::new();
            File::open(&self.state_path)
                .and_then(|mut file| file.read_to_string(&mut raw))
                .unwrap_or_else(|error| {
                    panic!(
                        "failed to read test container state {}: {error}",
                        self.state_path.display()
                    )
                });

            raw
        };
        let mut state = if raw.trim().is_empty() {
            SharedContainerState::default()
        } else {
            serde_json::from_str(&raw).unwrap_or_else(|error| {
                panic!(
                    "failed to parse test container state {}: {error}",
                    self.state_path.display()
                )
            })
        };
        state.normalize();
        state
    }

    /// Persists the state file atomically enough for test purposes (write + flush).
    ///
    /// # Panics
    ///
    /// Panics when state serialization, file creation, writing, or flushing fails.
    pub fn save(&self, state: &SharedContainerState) {
        let json = serde_json::to_vec(state)
            .unwrap_or_else(|error| panic!("failed to serialize test container state: {error}"));
        #[cfg(unix)]
        self.directory
            .atomic_write(
                self.state_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap(),
                &json,
            )
            .unwrap_or_else(|error| panic!("failed to write state: {error}"));
        #[cfg(not(unix))]
        {
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&self.state_path)
                .unwrap_or_else(|error| {
                    panic!(
                        "failed to open test container state {}: {error}",
                        self.state_path.display()
                    )
                });
            file.write_all(&json)
                .and_then(|()| file.write_all(b"\n"))
                .and_then(|()| file.flush())
                .unwrap_or_else(|error| {
                    panic!(
                        "failed to write test container state {}: {error}",
                        self.state_path.display()
                    )
                });
        }
    }
}

/// Lease that prunes reclaimable process entries from a service's state file on drop.
///
/// Test containers hold the lease so abnormal test binary exits still let the next run reclaim
/// orphaned resources.
pub struct ContainerLease {
    suite: TestContainerSuite,
    service: String,
}

impl ContainerLease {
    /// Creates a lease for `service` within `suite`.
    pub fn new(suite: TestContainerSuite, service: impl Into<String>) -> Self {
        Self {
            suite,
            service: service.into(),
        }
    }
}

impl Drop for ContainerLease {
    fn drop(&mut self) {
        let lock = ContainerStateLock::acquire(&self.suite, &self.service);
        let mut state = lock.load();
        let _ = state.prune_stale_before_current_execution();
        lock.save(&state);
    }
}

fn current_execution_id() -> Option<String> {
    std::env::var("NEXTEST_RUN_ID")
        .ok()
        .filter(|value| !value.is_empty())
}

fn process_is_running(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }

    // `kill` reserves zero and negative values for process-group or broadcast semantics. Some
    // implementations parse values above `i32::MAX` into a signed `pid_t` (for example,
    // `u32::MAX` becomes `-1`), which can make an invalid state-file entry look alive.
    if pid == 0 || i32::try_from(pid).is_err() {
        return false;
    }

    platform_process_is_running(pid)
}

#[cfg(unix)]
fn platform_process_is_running(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    let Some(pid) = rustix::process::Pid::from_raw(raw) else {
        return false;
    };
    // `kill(pid, 0)` without spawning `/bin/kill`, which distroless images lack (a missing tool
    // must not look like a dead process). EPERM means the process exists but we may not signal it.
    match rustix::process::test_kill_process(pid) {
        Ok(()) | Err(rustix::io::Errno::PERM) => true,
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn platform_process_is_running(pid: u32) -> bool {
    // Without a portable liveness probe, assume processes are alive so entries are kept.
    let _ = pid;
    true
}

#[cfg(test)]
#[expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
mod tests {
    use super::{
        ContainerLease, ContainerStateLock, DeadInCurrentRun, SharedContainerEndpoint,
        SharedContainerState, TestResource,
    };
    use crate::suite::TestContainerSuite;

    const NONE: [TestResource; 0] = [];

    fn database(name: &str) -> TestResource {
        TestResource::Database(name.to_owned())
    }

    fn user(name: &str) -> TestResource {
        TestResource::User(name.to_owned())
    }

    fn sorted_live(state: &SharedContainerState) -> Vec<TestResource> {
        let mut live = state
            .live_resources()
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        live.sort_unstable();
        live
    }

    #[test]
    fn state_registry_tracks_resources_per_process() {
        let mut state = SharedContainerState::default();
        state.remember_resource(42, &database("db_a"));
        state.remember_resource(42, &database("db_b"));
        state.remember_resource(42, &database("db_a"));
        state.remember_resource(7, &database("db_c"));

        assert_eq!(
            sorted_live(&state),
            [database("db_a"), database("db_b"), database("db_c")]
        );
    }

    /// A database and a user of one name are two resources.
    #[test]
    fn state_registry_types_its_entries() {
        let mut state = SharedContainerState::default();
        state.remember_resource(42, &database("forge_a"));
        state.remember_resource(42, &user("forge_a"));

        assert_eq!(sorted_live(&state), [database("forge_a"), user("forge_a")]);
        state.forget_resource(42, &user("forge_a"));
        assert_eq!(sorted_live(&state), [database("forge_a")]);
    }

    #[test]
    fn state_registry_forgets_cleaned_resources() {
        let mut state = SharedContainerState::default();
        state.remember_resource(42, &database("db_a"));
        state.remember_resource(42, &database("db_b"));

        state.forget_resource(42, &database("db_a"));
        assert_eq!(sorted_live(&state), [database("db_b")]);
        state.forget_resource(42, &database("db_b"));
        assert_eq!(sorted_live(&state), NONE);
    }

    #[test]
    fn state_registry_keeps_shared_resources_after_producer_exit() {
        let mut state = SharedContainerState::default();
        state.remember_resource(u32::MAX, &database("db_owned_by_dead_process"));
        state.remember_shared_resource("schema_template");

        assert_eq!(state.prune_stale(), [database("db_owned_by_dead_process")]);
        assert_eq!(state.shared_resources(), ["schema_template"]);

        state.forget_shared_resource("schema_template");
        assert_eq!(state.shared_resources(), [] as [String; 0]);
    }

    /// A file written before users were registered has bare database names; it reads as
    /// databases.
    #[test]
    fn state_file_without_users_reads_as_databases() {
        let state: SharedContainerState = serde_json::from_str(
            r#"{"pids":[42],"resources_by_pid":{"42":["db_b","db_a"]},"execution_id_by_pid":{},"shared_resources":["template"],"endpoint":null}"#,
        )
        .expect("a state file without users parses");

        assert_eq!(sorted_live(&state), [database("db_a"), database("db_b")]);
        assert_eq!(state.shared_resources(), ["template"]);
    }

    /// Databases stay bare names in `resources_by_pid`, the shape an older reader parses, and
    /// users go to a field it ignores; a state without users writes no `users_by_pid` at all.
    #[test]
    fn state_file_keeps_databases_in_the_older_shape() {
        let mut state = SharedContainerState::default();
        state.remember_resource(42, &database("db_a"));
        state.remember_resource(42, &user("forge_user"));

        let json = serde_json::to_value(&state).expect("state serializes");
        assert_eq!(json["resources_by_pid"]["42"], serde_json::json!(["db_a"]));
        assert_eq!(
            json["users_by_pid"]["42"],
            serde_json::json!(["forge_user"])
        );
        let read: SharedContainerState =
            serde_json::from_value(json).expect("the written state parses");
        assert_eq!(sorted_live(&read), [database("db_a"), user("forge_user")]);

        state.forget_resource(42, &user("forge_user"));
        let json = serde_json::to_value(&state).expect("state serializes");
        assert!(json.get("users_by_pid").is_none());
    }

    #[test]
    fn state_registry_round_trips_a_verified_endpoint() {
        let mut state = SharedContainerState::default();
        state.set_endpoint(SharedContainerEndpoint::new("mysql:8.4/container-a", 33061));

        let endpoint = state.endpoint().expect("endpoint should be present");
        assert!(endpoint.matches("mysql:8.4/container-a"));
        assert_eq!(endpoint.port(), 33061);

        state.clear_endpoint();
        assert!(state.endpoint().is_none());
    }

    #[test]
    fn prune_removes_dead_processes_and_returns_orphans() {
        let mut state = SharedContainerState::default();
        state.remember_resource(std::process::id(), &database("db_live"));
        state.remember_resource(u32::MAX, &database("db_dead"));
        state.remember_resource(u32::MAX, &user("user_dead"));

        let orphaned = state.prune_stale();

        assert_eq!(orphaned, [database("db_dead"), user("user_dead")]);
        assert_eq!(sorted_live(&state), [database("db_live")]);
    }

    #[test]
    fn prune_defers_dead_resources_from_the_current_execution() {
        let mut state = SharedContainerState::default();
        state.register_pid_for_execution(u32::MAX, Some("run-a"));
        state.remember_registered_resource(u32::MAX, &database("db_run_a"));

        assert_eq!(
            state.prune_stale_for_execution(
                std::process::id(),
                Some("run-a"),
                DeadInCurrentRun::Retain
            ),
            NONE
        );
        assert_eq!(sorted_live(&state), [database("db_run_a")]);

        assert_eq!(
            state.prune_stale_for_execution(
                std::process::id(),
                Some("run-b"),
                DeadInCurrentRun::Retain
            ),
            [database("db_run_a")]
        );
        assert_eq!(sorted_live(&state), NONE);
    }

    #[test]
    fn prune_during_current_execution_reclaims_dead_resources_and_keeps_live_resources() {
        let current_pid = std::process::id();
        let mut state = SharedContainerState::default();
        state.register_pid_for_execution(current_pid, Some("run-a"));
        state.remember_registered_resource(current_pid, &database("db_live"));
        state.register_pid_for_execution(u32::MAX, Some("run-a"));
        state.remember_registered_resource(u32::MAX, &database("db_dead"));

        assert_eq!(
            state.prune_stale_for_execution(current_pid, Some("run-a"), DeadInCurrentRun::Reclaim),
            [database("db_dead")]
        );
        assert_eq!(sorted_live(&state), [database("db_live")]);
    }

    #[test]
    fn prune_reclaims_a_reused_current_pid_from_an_older_execution() {
        let current_pid = std::process::id();
        let mut state = SharedContainerState::default();
        state.register_pid_for_execution(current_pid, Some("run-a"));
        state.remember_registered_resource(current_pid, &database("db_run_a"));

        assert_eq!(
            state.prune_stale_for_execution(current_pid, Some("run-b"), DeadInCurrentRun::Retain),
            [database("db_run_a")]
        );
        assert_eq!(sorted_live(&state), NONE);
    }

    #[test]
    fn lock_round_trips_state_through_json_file() {
        let suite = TestContainerSuite::new("forge-state-test");
        let lock = ContainerStateLock::acquire(&suite, "roundtrip");

        // The state file survives across test runs, so drop entries left by previous
        // (already exited) processes before asserting on what this run sees.
        let mut state = lock.load();
        let _ = state.prune_stale();
        state.remember_resource(std::process::id(), &database("db_persisted"));
        state.remember_resource(std::process::id(), &user("user_persisted"));
        lock.save(&state);

        let loaded = lock.load();
        assert_eq!(
            sorted_live(&loaded),
            [database("db_persisted"), user("user_persisted")]
        );
    }

    #[test]
    fn lease_drop_preserves_live_entries() {
        let suite = TestContainerSuite::new("forge-lease-test");
        {
            let lock = ContainerStateLock::acquire(&suite, "leased");
            let mut state = lock.load();
            state.remember_current_process_resource(&database("db_live"));
            lock.save(&state);
        }

        drop(ContainerLease::new(suite.clone(), "leased"));

        let lock = ContainerStateLock::acquire(&suite, "leased");
        assert_eq!(sorted_live(&lock.load()), [database("db_live")]);
    }
}

#[cfg(all(test, unix))]
mod security_regression {
    use super::*;
    #[test]
    fn planted_lock_link_does_not_truncate_target() {
        let suite = TestContainerSuite::new(&format!("security-{}", std::process::id()));
        let _guard = aster_forge_utils::raii::TempDirGuard::new(
            suite.state_dir().to_path_buf(),
            "container lock fixture",
        );
        let victim = suite.state_dir().join("victim");
        std::fs::write(&victim, b"keep").unwrap();
        let lock = suite.lock_path("symlink-test");
        std::os::unix::fs::symlink(&victim, &lock).unwrap();
        let result =
            std::panic::catch_unwind(|| ContainerStateLock::acquire(&suite, "symlink-test"));
        assert!(result.is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
        std::fs::remove_file(lock).unwrap();
        std::fs::remove_file(victim).unwrap();
    }
}
