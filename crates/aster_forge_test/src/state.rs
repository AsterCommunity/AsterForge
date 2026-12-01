//! Shared container state: lock files, per-process resource registry, and stale-process pruning.
//!
//! Test binaries from several processes may share one reusable container. The state file records
//! which process created which resources (for example per-test databases), so a later run can
//! clean up resources whose owner process already exited. During nextest runs, dead process
//! entries remain associated with the current run until a later run can reclaim them without
//! interleaving destructive cleanup with active schema provisioning.

use crate::suite::TestContainerSuite;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::File;
#[cfg(not(unix))]
use std::fs::OpenOptions;
#[cfg(not(unix))]
use std::io::{Read, Write};

/// Serializable registry of test processes and the resources they created.
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct SharedContainerState {
    #[serde(default)]
    pids: Vec<u32>,
    #[serde(default)]
    resources_by_pid: HashMap<u32, Vec<String>>,
    #[serde(default)]
    execution_id_by_pid: HashMap<u32, String>,
    #[serde(default)]
    shared_resources: Vec<String>,
    /// Server-side instance ids of per-process resources (Postgres database OIDs), kept per
    /// owning process: a later stale cleanup drops only the instance the exited process
    /// created, never a successor another process created under the same name.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    instances_by_pid: HashMap<u32, HashMap<String, u32>>,
    /// Resources of exited processes still awaiting cleanup, with their recorded instance.
    /// Kept apart from live registrations, so a cleanup never touches a live process's entry
    /// for the same name, and an interrupted cleanup resumes on the next start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_orphans: Vec<(String, Option<u32>)>,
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

    /// Records a resource (for example a per-test database name) owned by `pid`.
    pub fn remember_resource(&mut self, pid: u32, resource: &str) {
        self.register_pid(pid);
        self.remember_registered_resource(pid, resource);
    }

    /// Records a resource owned by the current test process and nextest run.
    pub fn remember_current_process_resource(&mut self, resource: &str) {
        self.register_current_process();
        self.remember_registered_resource(std::process::id(), resource);
    }

    fn remember_registered_resource(&mut self, pid: u32, resource: &str) {
        let resources = self.resources_by_pid.entry(pid).or_default();
        if !resources.iter().any(|name| name == resource) {
            resources.push(resource.to_string());
        }
        resources.sort_unstable();
    }

    /// Whether `pid` already has `resource` registered.
    #[cfg(any(feature = "postgres", feature = "postgres-native-tls"))]
    pub(crate) fn has_resource(&self, pid: u32, resource: &str) -> bool {
        self.resources_by_pid
            .get(&pid)
            .is_some_and(|resources| resources.iter().any(|name| name == resource))
    }

    /// Records which server-side instance of `resource` the registered process `pid` created.
    #[cfg(any(feature = "postgres", feature = "postgres-native-tls"))]
    pub(crate) fn remember_resource_instance(&mut self, pid: u32, resource: &str, instance: u32) {
        if self.pids.contains(&pid) {
            self.instances_by_pid
                .entry(pid)
                .or_default()
                .insert(resource.to_string(), instance);
        }
    }

    /// Removes one resource from `pid` after the owning test cleaned it up successfully.
    pub fn forget_resource(&mut self, pid: u32, resource: &str) {
        let remove_owner = if let Some(resources) = self.resources_by_pid.get_mut(&pid) {
            resources.retain(|name| name != resource);
            resources.is_empty()
        } else {
            false
        };
        if remove_owner {
            self.resources_by_pid.remove(&pid);
        }
        if let Some(instances) = self.instances_by_pid.get_mut(&pid) {
            instances.remove(resource);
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

    /// Returns resources attributed to registered processes.
    ///
    /// This can include resources from processes that exited during the current nextest run.
    pub fn live_resources(&self) -> Vec<&str> {
        self.resources_by_pid
            .values()
            .flatten()
            .map(String::as_str)
            .collect()
    }

    /// Removes entries whose process no longer exists and returns the orphaned resources.
    pub fn prune_stale(&mut self) -> Vec<String> {
        self.prune_stale_for_execution(std::process::id(), None, false)
    }

    /// Prunes resources from previous executions while retaining dead processes from this
    /// nextest run until the run finishes.
    ///
    /// Deferring same-run cleanup avoids interleaving large schema drops with schema creation in
    /// process-per-test database suites. A later run has a different `NEXTEST_RUN_ID` and reclaims
    /// the retained resources deterministically.
    pub fn prune_stale_before_current_execution(&mut self) -> Vec<String> {
        let execution_id = current_execution_id();
        self.prune_stale_for_execution(std::process::id(), execution_id.as_deref(), true)
    }

    /// Removes resources owned by exited processes, including processes from this nextest run.
    ///
    /// `PostgreSQL` uses this rolling policy because retaining every isolated database until the
    /// next run can exhaust ephemeral CI disks. Live processes and suite-scoped resources remain
    /// registered, so concurrent tests and reusable templates are not disturbed.
    ///
    /// Each orphaned resource comes with the instance its exited owner recorded, taken in the
    /// same registry lock, so a successor registered under the same name later cannot be
    /// mistaken for it.
    ///
    /// Newly orphaned resources join the pending orphans; all pending orphans are returned and
    /// stay recorded until [`Self::forget_orphan`] confirms their cleanup.
    #[cfg(any(feature = "postgres", feature = "postgres-native-tls"))]
    pub(crate) fn collect_orphans_during_current_execution(
        &mut self,
    ) -> Vec<(String, Option<u32>)> {
        for orphan in self.prune_stale_during_current_execution() {
            if !self.pending_orphans.contains(&orphan) {
                self.pending_orphans.push(orphan);
            }
        }
        self.pending_orphans.clone()
    }

    /// Removes one pending orphan after its cleanup finished.
    #[cfg(any(feature = "postgres", feature = "postgres-native-tls"))]
    pub(crate) fn forget_orphan(&mut self, resource: &str, instance: Option<u32>) {
        self.pending_orphans
            .retain(|(name, recorded)| name != resource || *recorded != instance);
    }

    #[cfg(any(feature = "postgres", feature = "postgres-native-tls"))]
    fn prune_stale_during_current_execution(&mut self) -> Vec<(String, Option<u32>)> {
        let execution_id = current_execution_id();
        self.prune_stale_with(
            std::process::id(),
            execution_id.as_deref(),
            false,
            process_state,
        )
    }

    fn prune_stale_for_execution(
        &mut self,
        current_pid: u32,
        current_execution_id: Option<&str>,
        defer_current_execution: bool,
    ) -> Vec<String> {
        self.prune_stale_with(
            current_pid,
            current_execution_id,
            defer_current_execution,
            process_state,
        )
        .into_iter()
        .map(|(resource, _)| resource)
        .collect()
    }

    fn prune_stale_with(
        &mut self,
        current_pid: u32,
        current_execution_id: Option<&str>,
        defer_current_execution: bool,
        state_of: impl Fn(u32) -> ProcessState,
    ) -> Vec<(String, Option<u32>)> {
        let stale_pids = self
            .pids
            .iter()
            .copied()
            .filter(|pid| {
                let recorded_execution_id = self.execution_id_by_pid.get(pid).map(String::as_str);
                let reused_by_current_process =
                    *pid == current_pid && recorded_execution_id != current_execution_id;
                // Only a confirmed exit releases resources; an unknown state keeps them.
                let exited = !state_of(*pid).may_be_running();
                let deferred_from_current_execution = defer_current_execution
                    && exited
                    && current_execution_id.is_some()
                    && recorded_execution_id == current_execution_id;

                reused_by_current_process || (exited && !deferred_from_current_execution)
            })
            .collect::<Vec<_>>();
        let orphaned = stale_pids
            .iter()
            .flat_map(|pid| {
                let instances = self.instances_by_pid.remove(pid).unwrap_or_default();
                self.resources_by_pid
                    .remove(pid)
                    .unwrap_or_default()
                    .into_iter()
                    .map(move |resource| {
                        let instance = instances.get(&resource).copied();
                        (resource, instance)
                    })
            })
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
        self.instances_by_pid
            .retain(|pid, instances| !instances.is_empty() && self.pids.binary_search(pid).is_ok());
        self.shared_resources.sort_unstable();
        self.shared_resources.dedup();
    }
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

/// Registers the current process for a freshly started dedicated server.
///
/// Resources registered under `service` by exited processes belonged to earlier dedicated
/// servers, which Docker removed with them, so they are forgotten instead of being handed to
/// the new server for cleanup. Live processes keep their registrations.
#[cfg(any(
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls"
))]
pub(crate) fn register_dedicated_process(suite: &TestContainerSuite, service: &str) {
    let lock = ContainerStateLock::acquire(suite, service);
    let mut state = lock.load();
    // Prune with this process's execution id: under nextest a plain `prune_stale` would treat
    // the live current process as a reused PID and drop the registrations of a dedicated
    // server it already started.
    let execution_id = current_execution_id();
    let _ = state.prune_stale_for_execution(std::process::id(), execution_id.as_deref(), false);
    state.register_current_process();
    lock.save(&state);
}

fn current_execution_id() -> Option<String> {
    std::env::var("NEXTEST_RUN_ID")
        .ok()
        .filter(|value| !value.is_empty())
}

/// Liveness of a registered test process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProcessState {
    /// The process is confirmed to have exited; its registrations can be released.
    Exited,
    /// The process exists.
    Running,
    /// Liveness could not be determined; callers must treat the process as possibly alive.
    Unknown,
}

impl ProcessState {
    /// Whether the process may still use resources: running or unknown.
    pub(crate) fn may_be_running(self) -> bool {
        self != Self::Exited
    }
}

pub(crate) fn process_state(pid: u32) -> ProcessState {
    if pid == std::process::id() {
        return ProcessState::Running;
    }

    // `kill` reserves zero and negative values for process-group or broadcast semantics. Some
    // implementations parse values above `i32::MAX` into a signed `pid_t` (for example,
    // `u32::MAX` becomes `-1`), which can make an invalid state-file entry look alive.
    if pid == 0 || i32::try_from(pid).is_err() {
        return ProcessState::Exited;
    }

    platform_process_state(pid)
}

#[cfg(unix)]
fn platform_process_state(pid: u32) -> ProcessState {
    let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return ProcessState::Exited;
    };
    match rustix::process::test_kill_process(pid) {
        // EPERM means the process exists but belongs to another user.
        Ok(()) | Err(rustix::io::Errno::PERM) => ProcessState::Running,
        Err(rustix::io::Errno::SRCH) => ProcessState::Exited,
        Err(_) => ProcessState::Unknown,
    }
}

#[cfg(windows)]
fn platform_process_state(pid: u32) -> ProcessState {
    // `tasklist` ships with every supported Windows version and exits successfully whether or
    // not the PID exists; a CSV row quoting the PID means it is running. Callers may hold a
    // cross-process lock, so a hung `tasklist` is killed after a bounded wait and reported as
    // unknown, which keeps the registration.
    const TASKLIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
    let Ok(mut child) = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return ProcessState::Unknown;
    };
    let deadline = std::time::Instant::now() + TASKLIST_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return ProcessState::Unknown;
            }
        }
    };
    let Ok(output) = child.wait_with_output() else {
        return ProcessState::Unknown;
    };
    classify_tasklist(
        status.success(),
        &String::from_utf8_lossy(&output.stdout),
        pid,
    )
}

/// Classifies one finished `tasklist /FI "PID eq <pid>" /FO CSV /NH` run.
///
/// A failed run is `Unknown`. A successful run with a CSV row whose second field is the quoted
/// PID is `Running`; without one the PID is `Exited`. The "no tasks" notice is localized (for
/// example `INFO:` or `信息:`), so its text is never inspected. Every CSV field is quoted and
/// Windows file names cannot contain `"`, so `","` only ever separates fields, even when the
/// image name contains a comma.
#[cfg(any(windows, test))]
fn classify_tasklist(succeeded: bool, stdout: &str, pid: u32) -> ProcessState {
    if !succeeded {
        return ProcessState::Unknown;
    }
    let pid = pid.to_string();
    if stdout.lines().any(|line| {
        line.trim()
            .trim_matches('"')
            .split("\",\"")
            .nth(1)
            .is_some_and(|field| field == pid)
    }) {
        ProcessState::Running
    } else {
        ProcessState::Exited
    }
}

#[cfg(not(any(unix, windows)))]
fn platform_process_state(_pid: u32) -> ProcessState {
    ProcessState::Unknown
}

#[cfg(test)]
mod tests {
    use super::{ContainerLease, ContainerStateLock, SharedContainerState};
    use crate::suite::TestContainerSuite;

    #[test]
    fn state_registry_tracks_resources_per_process() {
        let mut state = SharedContainerState::default();
        state.remember_resource(42, "db_a");
        state.remember_resource(42, "db_b");
        state.remember_resource(42, "db_a");
        state.remember_resource(7, "db_c");

        let mut live = state.live_resources();
        live.sort_unstable();
        assert_eq!(live, vec!["db_a", "db_b", "db_c"]);
    }

    #[test]
    fn state_registry_forgets_cleaned_resources() {
        let mut state = SharedContainerState::default();
        state.remember_resource(42, "db_a");
        state.remember_resource(42, "db_b");

        state.forget_resource(42, "db_a");
        assert_eq!(state.live_resources(), vec!["db_b"]);
        state.forget_resource(42, "db_b");
        assert_eq!(state.live_resources(), [] as [&str; 0]);
    }

    #[test]
    fn state_registry_keeps_shared_resources_after_producer_exit() {
        let mut state = SharedContainerState::default();
        state.remember_resource(u32::MAX, "db_owned_by_dead_process");
        state.remember_shared_resource("schema_template");

        assert_eq!(
            state.prune_stale(),
            vec!["db_owned_by_dead_process".to_string()]
        );
        assert_eq!(state.shared_resources(), ["schema_template"]);

        state.forget_shared_resource("schema_template");
        assert_eq!(state.shared_resources(), [] as [String; 0]);
    }

    #[test]
    fn a_live_other_process_is_running_until_it_exits() {
        use super::{ProcessState, process_state};
        // A real second process, checked through the platform probe (`tasklist` on Windows).
        // Spawned directly (not through a shell), so the probed, killed and reaped PID is the
        // long-lived process itself.
        let mut child = if cfg!(windows) {
            std::process::Command::new("ping")
                .args(["-n", "30", "127.0.0.1"])
                .stdout(std::process::Stdio::null())
                .spawn()
        } else {
            std::process::Command::new("sleep").arg("30").spawn()
        }
        .expect("long-lived child should spawn");
        let pid = child.id();
        assert_eq!(process_state(pid), ProcessState::Running);
        child.kill().expect("child should be killable");
        child.wait().expect("child should be reaped");
        assert_eq!(process_state(pid), ProcessState::Exited);
    }

    #[test]
    fn tasklist_results_classify_without_localized_text() {
        use super::{ProcessState, classify_tasklist};
        let row = "\"build,worker.exe\",\"4242\",\"Console\",\"1\",\"10,000 K\"";
        assert_eq!(classify_tasklist(true, row, 4242), ProcessState::Running);
        assert_eq!(classify_tasklist(true, row, 424), ProcessState::Exited);
        assert_eq!(
            classify_tasklist(true, "信息: 没有运行的任务匹配指定标准。", 4242),
            ProcessState::Exited
        );
        assert_eq!(classify_tasklist(true, "", 4242), ProcessState::Exited);
        // A failed or timed-out run (both reported as unsuccessful) is never "exited".
        assert_eq!(classify_tasklist(false, row, 4242), ProcessState::Unknown);
        assert_eq!(classify_tasklist(false, "", 4242), ProcessState::Unknown);
    }

    #[test]
    fn unknown_liveness_keeps_registrations() {
        use super::ProcessState;
        let mut state = SharedContainerState::default();
        state.register_pid_for_execution(4242, None);
        state.remember_registered_resource(4242, "db_unknown");
        state.register_pid_for_execution(4343, None);
        state.remember_registered_resource(4343, "db_exited");
        let orphaned = state.prune_stale_with(std::process::id(), None, false, |pid| {
            if pid == 4242 {
                ProcessState::Unknown
            } else {
                ProcessState::Exited
            }
        });
        assert_eq!(orphaned, vec![("db_exited".to_owned(), None)]);
        assert_eq!(state.live_resources(), vec!["db_unknown"]);
    }

    #[cfg(any(feature = "postgres", feature = "postgres-native-tls"))]
    #[test]
    fn pending_orphans_stay_until_their_cleanup_is_confirmed() {
        let mut state = SharedContainerState::default();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let dead = child.id();
        child.wait().unwrap();
        state.register_pid_for_execution(dead, None);
        state.remember_registered_resource(dead, "db");
        state.remember_resource_instance(dead, "db", 7);
        // Collected orphans survive an interrupted cleanup and are not re-attributed.
        assert_eq!(
            state.collect_orphans_during_current_execution(),
            [("db".to_owned(), Some(7))]
        );
        assert!(state.live_resources().is_empty());
        assert_eq!(
            state.collect_orphans_during_current_execution(),
            [("db".to_owned(), Some(7))]
        );
        state.forget_orphan("db", Some(7));
        assert!(state.collect_orphans_during_current_execution().is_empty());
    }

    #[cfg(any(feature = "postgres", feature = "postgres-native-tls"))]
    #[test]
    fn orphans_carry_their_own_owners_instance() {
        use super::ProcessState;
        let mut state = SharedContainerState::default();
        // An exited and a live process both registered `db` (one after the other dropped it).
        state.register_pid_for_execution(4242, None);
        state.remember_registered_resource(4242, "db");
        state.remember_resource_instance(4242, "db", 1);
        state.register_pid_for_execution(4343, None);
        state.remember_registered_resource(4343, "db");
        state.remember_resource_instance(4343, "db", 2);
        let orphaned = state.prune_stale_with(std::process::id(), None, false, |pid| {
            if pid == 4242 {
                ProcessState::Exited
            } else {
                ProcessState::Running
            }
        });
        assert_eq!(orphaned, vec![("db".to_owned(), Some(1))]);
        let orphaned =
            state.prune_stale_with(std::process::id(), None, false, |_| ProcessState::Exited);
        assert_eq!(orphaned, vec![("db".to_owned(), Some(2))]);
    }

    #[test]
    fn process_state_distinguishes_running_and_exited_processes() {
        use super::{ProcessState, process_state};
        assert_eq!(process_state(std::process::id()), ProcessState::Running);
        assert_eq!(process_state(0), ProcessState::Exited);
        assert_eq!(process_state(u32::MAX), ProcessState::Exited);

        let mut child = std::process::Command::new(if cfg!(windows) { "cmd" } else { "sh" })
            .args(if cfg!(windows) {
                ["/C", "exit"]
            } else {
                ["-c", "exit"]
            })
            .spawn()
            .expect("short-lived child should spawn");
        let pid = child.id();
        child.wait().expect("child should exit");
        assert_eq!(process_state(pid), ProcessState::Exited);
        assert!(ProcessState::Unknown.may_be_running());
    }

    #[test]
    fn prune_removes_dead_processes_and_returns_orphans() {
        let mut state = SharedContainerState::default();
        state.remember_resource(std::process::id(), "db_live");
        state.remember_resource(u32::MAX, "db_dead");

        let orphaned = state.prune_stale();

        assert_eq!(orphaned, vec!["db_dead".to_string()]);
        assert_eq!(state.live_resources(), vec!["db_live"]);
    }

    #[test]
    fn prune_defers_dead_resources_from_the_current_execution() {
        let mut state = SharedContainerState::default();
        state.register_pid_for_execution(u32::MAX, Some("run-a"));
        state.remember_registered_resource(u32::MAX, "db_run_a");

        assert_eq!(
            state.prune_stale_for_execution(std::process::id(), Some("run-a"), true),
            [] as [std::string::String; 0]
        );
        assert_eq!(state.live_resources(), vec!["db_run_a"]);

        assert_eq!(
            state.prune_stale_for_execution(std::process::id(), Some("run-b"), true),
            vec!["db_run_a".to_string()]
        );
        assert_eq!(state.live_resources(), [] as [&str; 0]);
    }

    #[test]
    fn prune_during_current_execution_reclaims_dead_resources_and_keeps_live_resources() {
        let current_pid = std::process::id();
        let mut state = SharedContainerState::default();
        state.register_pid_for_execution(current_pid, Some("run-a"));
        state.remember_registered_resource(current_pid, "db_live");
        state.register_pid_for_execution(u32::MAX, Some("run-a"));
        state.remember_registered_resource(u32::MAX, "db_dead");

        assert_eq!(
            state.prune_stale_for_execution(current_pid, Some("run-a"), false),
            vec!["db_dead".to_string()]
        );
        assert_eq!(state.live_resources(), vec!["db_live"]);
    }

    #[test]
    fn prune_reclaims_a_reused_current_pid_from_an_older_execution() {
        let current_pid = std::process::id();
        let mut state = SharedContainerState::default();
        state.register_pid_for_execution(current_pid, Some("run-a"));
        state.remember_registered_resource(current_pid, "db_run_a");

        assert_eq!(
            state.prune_stale_for_execution(current_pid, Some("run-b"), true),
            vec!["db_run_a".to_string()]
        );
        assert_eq!(state.live_resources(), [] as [&str; 0]);
    }

    #[test]
    fn lock_round_trips_state_through_json_file() {
        let suite = TestContainerSuite::new("forge-state-test");
        let lock = ContainerStateLock::acquire(&suite, "roundtrip");

        // The state file survives across test runs, so drop entries left by previous
        // (already exited) processes before asserting on what this run sees.
        let mut state = lock.load();
        let _ = state.prune_stale();
        state.remember_resource(std::process::id(), "db_persisted");
        lock.save(&state);

        let loaded = lock.load();
        assert_eq!(loaded.live_resources(), vec!["db_persisted"]);
    }

    #[test]
    fn lease_drop_preserves_live_entries() {
        let suite = TestContainerSuite::new("forge-lease-test");
        {
            let lock = ContainerStateLock::acquire(&suite, "leased");
            let mut state = lock.load();
            state.remember_current_process_resource("db_live");
            lock.save(&state);
        }

        drop(ContainerLease::new(suite.clone(), "leased"));

        let lock = ContainerStateLock::acquire(&suite, "leased");
        assert_eq!(lock.load().live_resources(), vec!["db_live"]);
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
