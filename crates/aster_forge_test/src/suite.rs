//! Test-suite identity shared by container helpers.

#![expect(
    clippy::panic,
    reason = "test support: a broken test environment panics with a message (crate docs)"
)]

use crate::reap::{CHECKOUT_LABEL, SUITE_LABEL};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use testcontainers::ReuseDirective;
use testcontainers::core::{ContainerRequest, Image, ImageExt};

/// Identity of a test suite that owns shared containers.
///
/// The suite name keeps containers from different products apart, while a hash of the current
/// working directory isolates parallel checkouts of the same product on one machine. Cargo runs
/// test binaries with the package directory as working directory, so each checkout gets its own
/// instance id without any compile-time env tricks.
///
/// Every reusable container also records that directory and the suite name in Docker labels, so
/// [`crate::reap::reap_orphaned_containers`] can remove the containers of a deleted checkout.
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
    /// The name becomes part of container names and lock file paths, so it must be non-empty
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
            instance: checkout().instance.clone(),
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

    /// Returns the shared container name for a service.
    #[must_use]
    pub fn container_name(&self, service: &str) -> String {
        format!(
            "{}{}-{}-{service}",
            crate::reap::CONTAINER_NAME_PREFIX,
            self.name,
            self.instance
        )
    }

    /// Returns the checkout directory this process's containers belong to: the working
    /// directory the test binary started in.
    #[must_use]
    pub fn checkout(&self) -> &Path {
        &checkout().path
    }

    pub(crate) fn instance(&self) -> &str {
        &self.instance
    }

    /// Labels recording which checkout and suite a test container belongs to.
    ///
    /// # Panics
    ///
    /// Panics when the checkout path is not valid UTF-8: a lossy label could name a different
    /// path, and the reaper would then remove a live checkout's container.
    fn container_labels(&self) -> [(&'static str, String); 2] {
        let checkout = self.checkout();
        let checkout = checkout.to_str().unwrap_or_else(|| {
            panic!(
                "test container checkout path {} is not valid UTF-8, so it cannot be recorded in \
                 the {CHECKOUT_LABEL} Docker label; run the tests from a UTF-8 path",
                checkout.display()
            )
        });
        [
            (CHECKOUT_LABEL, checkout.to_owned()),
            (SUITE_LABEL, self.name.clone()),
        ]
    }

    /// Turns `image` into the suite's reusable container request for `service`: named
    /// [`Self::container_name`], reused across runs, and labelled with this checkout and suite
    /// so [`crate::reap::reap_orphaned_containers`] removes it once the checkout is deleted.
    ///
    /// Products that run their own images use this instead of naming containers by hand.
    ///
    /// # Panics
    ///
    /// Panics when the checkout path is not valid UTF-8.
    pub fn reusable_container<I: Image>(
        &self,
        image: impl Into<ContainerRequest<I>>,
        service: &str,
    ) -> ContainerRequest<I> {
        image
            .into()
            .with_container_name(self.container_name(service))
            .with_reuse(ReuseDirective::Always)
            .with_labels(self.container_labels())
    }

    /// Turns `image` into a request for a container of one test alone, for a test that changes
    /// what every session of the server sees (it turns the whole server read-only): named
    /// `aster-test-<suite>-<instance>-<service>-<process>-<n>`, unique per call, never reused, so
    /// `testcontainers` removes it when the test drops its handle. It carries the same checkout and
    /// suite labels as [`Self::reusable_container`], so a container a crashed test left behind is
    /// removed with its checkout by [`crate::reap::reap_orphaned_containers`], like every other
    /// test container.
    ///
    /// # Panics
    ///
    /// Panics when the checkout path is not valid UTF-8.
    pub fn disposable_container<I: Image>(
        &self,
        image: impl Into<ContainerRequest<I>>,
        service: &str,
    ) -> ContainerRequest<I> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let unique = format!("{service}-{}-{n}", std::process::id());
        image
            .into()
            .with_container_name(self.container_name(&unique))
            .with_labels(self.container_labels())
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

/// The checkout directory of this process and its instance id.
struct Checkout {
    path: PathBuf,
    instance: String,
}

fn checkout() -> &'static Checkout {
    static CHECKOUT: OnceLock<Checkout> = OnceLock::new();
    CHECKOUT.get_or_init(|| {
        let path = std::env::current_dir().unwrap_or_else(|error| {
            panic!(
                "test container suites identify the checkout by the working directory, which \
                 cannot be read: {error}"
            )
        });
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        path.hash(&mut hasher);
        Checkout {
            instance: format!("{:016x}", hasher.finish()),
            path,
        }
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

        let container = suite.container_name("redis");
        assert!(container.starts_with("aster-test-forge-test-"));
        assert!(container.ends_with("-redis"));
        assert!(container.contains(&format!("-{}-", suite.instance())));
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

    #[test]
    fn suite_checkout_is_the_absolute_working_directory() {
        let suite = TestContainerSuite::new("forge-test-checkout");
        assert_eq!(suite.checkout(), std::env::current_dir().unwrap());
        assert!(suite.checkout().is_absolute());
    }

    #[test]
    fn reusable_container_records_the_checkout_and_suite_labels() {
        use crate::reap::{CHECKOUT_LABEL, SUITE_LABEL};
        use testcontainers::GenericImage;

        let suite = TestContainerSuite::new("forge-test-labels");
        let request = suite.reusable_container(GenericImage::new("redis", "7-alpine"), "redis");
        let labels = request.labels();
        assert_eq!(
            labels.get(CHECKOUT_LABEL).map(String::as_str),
            suite.checkout().to_str()
        );
        assert_eq!(
            labels.get(SUITE_LABEL).map(String::as_str),
            Some("forge-test-labels")
        );
        assert_eq!(
            request.container_name().as_deref(),
            Some(suite.container_name("redis").as_str())
        );
        assert_eq!(request.reuse(), testcontainers::ReuseDirective::Always);
    }

    #[test]
    fn disposable_containers_are_labelled_unique_and_not_reused() {
        use crate::reap::{CHECKOUT_LABEL, SUITE_LABEL};
        use testcontainers::GenericImage;

        let suite = TestContainerSuite::new("forge-test-disposable");
        let first = suite.disposable_container(GenericImage::new("postgres", "16"), "postgres");
        let second = suite.disposable_container(GenericImage::new("postgres", "16"), "postgres");
        for request in [&first, &second] {
            let labels = request.labels();
            assert_eq!(
                labels.get(CHECKOUT_LABEL).map(String::as_str),
                suite.checkout().to_str()
            );
            assert_eq!(
                labels.get(SUITE_LABEL).map(String::as_str),
                Some("forge-test-disposable")
            );
            assert_eq!(request.reuse(), testcontainers::ReuseDirective::Never);
            // The reaper recognizes the name as one of the suite's containers.
            let name = request.container_name().clone().unwrap_or_default();
            assert!(
                crate::reap::parse_container_name(&name, "forge-test-disposable").is_some(),
                "{name}"
            );
            assert!(
                name.starts_with(&suite.container_name("postgres-")),
                "{name}"
            );
        }
        assert_ne!(first.container_name(), second.container_name());
    }
}
