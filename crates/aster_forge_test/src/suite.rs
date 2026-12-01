//! Test-suite identity shared by container helpers.

use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Identity of a test suite that owns shared containers.
///
/// The suite name keeps containers from different products apart, while a hash of the current
/// working directory isolates parallel checkouts of the same product on one machine. Both are
/// recorded as Docker labels on every shared container. Cargo runs test binaries with the package
/// directory as working directory, so each checkout gets its own instance id without any
/// compile-time env tricks.
#[derive(Debug, Clone)]
pub struct TestContainerSuite {
    name: String,
    state_dir: PathBuf,
    instance: String,
    #[cfg(unix)]
    pub(crate) directory: std::sync::Arc<aster_forge_utils::state_directory::StateDirectory>,
}

impl TestContainerSuite {
    /// Creates a suite rooted at `<temp dir>/aster-testcontainers-<uid>-<name>` on Unix.
    /// Other platforms retain the suite-named temporary directory.
    ///
    /// The name becomes part of container names, labels and lock file paths, so it must be non-empty
    /// ASCII alphanumeric or `-`.
    ///
    /// # Panics
    ///
    /// Panics when `name` is invalid or the suite state directory cannot be created.
    #[must_use]
    pub fn new(name: &str) -> Self {
        assert!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
            "test container suite name must be non-empty ascii alphanumeric or '-': {name:?}"
        );
        #[cfg(unix)]
        let state_dir = std::env::temp_dir().join(format!(
            "aster-testcontainers-{}-{name}",
            rustix::process::geteuid().as_raw()
        ));
        #[cfg(not(unix))]
        let state_dir = std::env::temp_dir().join(format!("aster-testcontainers-{name}"));
        #[cfg(unix)]
        let directory = std::sync::Arc::new(
            aster_forge_utils::state_directory::StateDirectory::open(&state_dir).unwrap_or_else(
                |error| {
                    panic!(
                        "unsafe test state directory {}: {error}",
                        state_dir.display()
                    )
                },
            ),
        );
        #[cfg(not(unix))]
        std::fs::create_dir_all(&state_dir).unwrap_or_else(|error| {
            panic!(
                "failed to create test container state dir {}: {error}",
                state_dir.display()
            )
        });
        Self {
            name: name.to_string(),
            state_dir,
            instance: instance_id().to_string(),
            #[cfg(unix)]
            directory,
        }
    }

    /// Returns the suite name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the directory holding lock files and state JSON for this suite.
    #[must_use]
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    #[cfg(feature = "docker")]
    pub(crate) fn instance(&self) -> &str {
        &self.instance
    }

    /// Force-removes every shared container this suite created, across all checkouts, and returns
    /// how many were removed.
    ///
    /// This is the manual cleanup tool. Only containers that carry this suite's Forge labels are
    /// selected; dedicated containers and containers without Forge labels are never touched.
    ///
    /// # Panics
    ///
    /// Panics when Docker cannot list or remove the containers.
    #[cfg(feature = "docker")]
    pub async fn remove_containers(&self) -> usize {
        crate::containers::remove_suite_containers(&self.name).await
    }

    pub(crate) fn lock_path(&self, service: &str) -> PathBuf {
        self.state_dir
            .join(format!("{}-{}-{service}.lock", self.name, self.instance))
    }

    pub(crate) fn state_path(&self, service: &str) -> PathBuf {
        self.state_dir
            .join(format!("{}-{}-{service}.json", self.name, self.instance))
    }

    pub(crate) fn fixture_lock_path(&self, fixture: &str) -> PathBuf {
        self.state_dir.join(format!(
            "{}-{}-fixture-{fixture}.lock",
            self.name, self.instance
        ))
    }

    pub(crate) fn fixture_state_path(&self, fixture: &str) -> PathBuf {
        self.state_dir.join(format!(
            "{}-{}-fixture-{fixture}.json",
            self.name, self.instance
        ))
    }
}

fn instance_id() -> &'static str {
    static INSTANCE: OnceLock<String> = OnceLock::new();
    INSTANCE.get_or_init(|| {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .hash(&mut hasher);
        format!("{:016x}", hasher.finish())
    })
}

#[cfg(test)]
mod tests {
    use super::TestContainerSuite;

    #[test]
    fn suite_rejects_invalid_names() {
        for name in ["", "has space", "has/slash", "中文"] {
            let result = std::panic::catch_unwind(|| TestContainerSuite::new(name));
            assert!(result.is_err(), "suite name {name:?} should be rejected");
        }
    }

    #[test]
    fn suite_builds_scoped_paths_and_container_names() {
        let suite = TestContainerSuite::new("forge-test");
        assert_eq!(suite.name(), "forge-test");
        assert!(
            suite
                .state_dir()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("forge-test")
        );

        assert_ne!(suite.lock_path("redis"), suite.state_path("redis"));
        assert_ne!(
            suite.fixture_lock_path("database-template"),
            suite.fixture_state_path("database-template")
        );
        assert!(
            suite
                .fixture_state_path("database-template")
                .file_name()
                .expect("fixture state path should have a file name")
                .to_string_lossy()
                .contains(&suite.instance)
        );
    }
}
